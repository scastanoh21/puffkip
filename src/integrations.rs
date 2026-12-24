//! The manifest stores ownership of individual entries, never whole client configs.
use crate::{
    changes::{self, Change, Node},
    distribution, registry, setup, shims,
};
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs::File,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};

const SKILL: &str = include_str!("../skills/puffkip/SKILL.md");
pub(crate) const DIR: &str = ".local/share/puffkip/shims";
const STATE: &str = ".puffkip/integrations.json";
const INSTRUCTION: &str = "<!-- puffkip instructions begin -->\nUse the puffkip skill for authorized heavy builds on this host. Check the local queue first. Do not retry an uncertain job or wrap an entire shell.\n<!-- puffkip instructions end -->\n";
const OLD_PATH_BLOCK: &str = r#"# puffkip shims begin
case ":${PATH-}:" in
  *":$HOME/.local/share/puffkip/shims:"*) ;;
  *) export PATH="$HOME/.local/share/puffkip/shims${PATH:+:$PATH}" ;;
esac
# puffkip shims end
"#;

const PATH_BLOCK: &str = r#"# puffkip shims begin
case ":${PATH-}:" in
  ":$HOME/.local/share/puffkip/shims:"*) ;;
  *) export PATH="$HOME/.local/share/puffkip/shims${PATH:+:$PATH}" ;;
esac
# puffkip shims end
"#;
const ACTIVATE: &str = r#"# Managed by Puffkip. Source this file from bash or zsh in this project:
#   source .puffkip/activate.sh
if _puffkip_shims=$(puffkip shims path 2>/dev/null) && [ -n "$_puffkip_shims" ]; then
  case ":${PATH-}:" in
    ":$_puffkip_shims:"*) ;;
    *) export PATH="$_puffkip_shims${PATH:+:$PATH}" ;;
  esac
else
  printf '%s\n' 'puffkip: could not verify the managed shim path' >&2
fi
unset _puffkip_shims
"#;
const ACTIVATE_PATH: &str = ".puffkip/activate.sh";
const MARKER_PATH: &str = ".puffkip/managed-activation-v1";
const MARKER: &str = "puffkip managed project activation v1\n";
const HOOK_ARRAY: &str = "hooks.PreToolUse";
const CODEX_HOOK_NOTE: &str = "Codex asks for approval of new hooks: open Codex and run /hooks";

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
pub enum Client {
    #[value(alias = "claude-code")]
    Claude,
    Codex,
    Opencode,
    Pi,
    Omp,
    #[value(alias = "antigravity")]
    Agy,
    All,
}
#[derive(Args, Debug, Default)]
pub struct Confirm {
    /// Apply the preview.
    #[arg(long, conflicts_with = "dry_run")]
    pub yes: bool,
    #[arg(long)]
    pub dry_run: bool,
}
#[derive(Args, Debug)]
pub struct Selection {
    #[arg(value_enum)]
    client: Client,
    /// Manage only this client's guidance, independently of MCP and skills.
    #[arg(long)]
    instructions: bool,
    /// Manage only this client's agent hook, independently of MCP and skills.
    #[arg(long, conflicts_with = "instructions")]
    hooks: bool,
    #[command(flatten)]
    confirm: Confirm,
}
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Inspect local registrations, links and optional guidance.
    List,
    Enable {
        #[command(flatten)]
        selection: Selection,
        /// Confirm ownership of identical R11 entries.
        #[arg(long)]
        adopt: bool,
        #[arg(long)]
        host: Option<String>,
    },
    Disable(Selection),
}
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// pnpm, cargo, tsc, vite, vitest, docker, docker-compose and npx.
    Standard,
    /// Standard plus node, rustc, npm, yarn, bun and go.
    Extended,
}
#[derive(Subcommand, Debug)]
pub enum ShimCommand {
    /// Print the verified shim directory for a local launcher PATH.
    Path,
    List,
    Enable {
        #[arg(value_enum, default_value = "standard")]
        profile: Profile,
        /// Also add a managed PATH block to the selected rc file.
        #[arg(long,value_parser=["bash","zsh"])]
        shell: Option<String>,
        #[command(flatten)]
        confirm: Confirm,
    },
    Disable(Confirm),
    /// Run one command with shims first on PATH.
    Exec {
        #[arg(last = true, required = true)]
        argv: Vec<OsString>,
    },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    path: PathBuf,
    hash: String,
    created: bool,
    newline: bool,
    host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_parents: Option<bool>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u8,
    entries: BTreeMap<String, Record>,
}
struct Target {
    path: PathBuf,
    kind: Kind,
}
enum Kind {
    Block(&'static str),
    Link(PathBuf),
    Skill,
    Mcp(Client),
    Hook(Client),
    Plugin(fn(&str) -> String),
}
pub(crate) fn tracked() -> io::Result<bool> {
    Ok(changes::read(&distribution::home()?.join(STATE))? != Node::Missing)
}
fn digest(data: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(data))
}
fn text(node: &Node) -> io::Result<&str> {
    match node {
        Node::Missing => Ok(""),
        Node::File(data) => std::str::from_utf8(data).map_err(io::Error::other),
        _ => Err(io::Error::other("expected regular file")),
    }
}
fn section(client: Client) -> (&'static str, &'static str) {
    match client {
        Client::Codex => ("toml", "mcp_servers"),
        Client::Opencode => ("jsonc", "mcp.servers"),
        _ => ("json", "mcpServers"),
    }
}
fn mcp(client: Client, exe: &Path, host: &str) -> Value {
    let args = json!(["mcp", "--host", host]);
    match client {
        Client::Claude => json!({"type":"stdio","command":exe,"args":args,"env":{}}),
        Client::Opencode => json!({"type":"local","command":[exe,"mcp","--host",host]}),
        _ => json!({"command":exe,"args":args}),
    }
}
fn hook_agent(client: Client) -> io::Result<crate::hooks::Agent> {
    match client {
        Client::Claude => Ok(crate::hooks::Agent::Claude),
        Client::Codex => Ok(crate::hooks::Agent::Codex),
        _ => Err(io::Error::other("hooks are not available for this client")),
    }
}
/// Whether a hook command starts this program: `"…/puffkip" hook <client>`.
///
/// Other tools may mention both words, so the program itself is checked.
fn runs_our_hook(command: &str, client: &str) -> bool {
    let command = command.trim_start();
    let (program, rest) = match command.strip_prefix('"') {
        Some(quoted) => match quoted.split_once('"') {
            Some(parts) => parts,
            None => return false,
        },
        None => match command.split_once(char::is_whitespace) {
            Some(parts) => parts,
            None => return false,
        },
    };
    let name = program.rsplit('/').next().unwrap_or_default();
    let mut words = rest.split_whitespace();
    (name == "puffkip" || name.starts_with("puffkip-"))
        && words.next() == Some("hook")
        && words.next() == Some(client)
}
fn is_our_hook(value: &Value, client: Client) -> bool {
    let client = match client {
        Client::Claude => "claude",
        Client::Codex => "codex",
        _ => return false,
    };
    value
        .get("hooks")
        .and_then(Value::as_array)
        .is_some_and(|hooks| {
            hooks.iter().any(|hook| {
                hook.get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|command| runs_our_hook(command, client))
            })
        })
}
fn hook_element(client: Client, exe: &Path) -> io::Result<Value> {
    let exe = exe
        .to_str()
        .ok_or_else(|| io::Error::other("expected UTF-8 executable path"))?;
    let command = crate::hooks::installed_command(hook_agent(client)?, exe);
    let mut hook = json!({"type": "command", "command": command, "timeout": 10});
    if client == Client::Codex {
        // Codex lists a hook by this text and calls it unnamed without one.
        hook["statusMessage"] = json!("Puffkip: queue heavy builds");
    }
    Ok(json!({"matcher": "Bash", "hooks": [hook]}))
}
fn codex_active_key(key: &str) -> bool {
    matches!(
        key,
        "codex-active.mcp" | "codex-active.instructions" | "codex-active.hook"
    )
}
fn block_range(body: &str, block: &str) -> io::Result<Option<std::ops::Range<usize>>> {
    let start = block.lines().next().unwrap();
    let end = block.lines().last().unwrap();
    if !body.contains(start) && !body.contains(end) {
        return Ok(None);
    }
    if body.matches(start).count() != 1 || body.matches(end).count() != 1 {
        return Err(io::Error::other("ambiguous managed markers"));
    }
    let block = if block == PATH_BLOCK && body.contains(OLD_PATH_BLOCK) {
        OLD_PATH_BLOCK
    } else {
        block
    };
    let pos = body
        .find(block)
        .filter(|i| *i == 0 || body[..*i].ends_with('\n'))
        .ok_or_else(|| io::Error::other("edited managed block"))?;
    Ok(Some(pos..pos + block.len()))
}
impl Target {
    fn observed(&self, node: &Node) -> io::Result<Option<String>> {
        if *node == Node::Missing {
            return Ok(None);
        }
        Ok(match &self.kind {
            Kind::Link(_) => {
                if let Node::Link(path) = node {
                    Some(digest(path.as_os_str().as_encoded_bytes()))
                } else {
                    return Err(io::Error::other("expected symlink"));
                }
            }
            Kind::Skill | Kind::Plugin(_) => Some(digest(text(node)?)),
            Kind::Block(block) => {
                let body = text(node)?;
                block_range(body, block)?.map(|range| digest(&body[range]))
            }
            Kind::Mcp(client) => {
                let (fmt, s) = section(*client);
                registry::entry(fmt, text(node)?, s, "puffkip")?.map(|v| digest(v.to_string()))
            }
            Kind::Hook(client) => {
                let predicate = |value: &Value| is_our_hook(value, *client);
                registry::array_entry("json", text(node)?, HOOK_ARRAY, &predicate)?
                    .map(|value| digest(value.to_string()))
            }
        })
    }
    fn render(&self, node: &Node, exe: &Path, r: &Record, enable: bool) -> io::Result<Node> {
        let edited = match &self.kind {
            Kind::Link(link) => {
                return Ok(if enable {
                    Node::Link(link.clone())
                } else {
                    Node::Missing
                });
            }
            Kind::Skill => {
                return Ok(if enable {
                    Node::File(SKILL.as_bytes().to_vec())
                } else {
                    Node::Missing
                });
            }
            Kind::Block(block) => {
                let mut body = text(node)?.to_owned();
                if enable
                    && *block == PATH_BLOCK
                    && let Some(range) = block_range(&body, block)?
                {
                    body.replace_range(range, block);
                } else if enable {
                    if r.newline {
                        body.push('\n')
                    }
                    body.push_str(block);
                } else if let Some(mut range) = block_range(&body, block)? {
                    if r.newline && range.start > 0 && range.end == body.len() {
                        range.start -= 1
                    }
                    body.replace_range(range, "");
                }
                body
            }
            Kind::Mcp(client) => {
                let (fmt, s) = section(*client);
                let value =
                    enable.then(|| mcp(*client, exe, r.host.as_deref().unwrap_or_default()));
                registry::edit(fmt, text(node)?, s, "puffkip", value.as_ref())?
            }
            Kind::Plugin(render) => {
                return Ok(if enable {
                    let exe = exe
                        .to_str()
                        .ok_or_else(|| io::Error::other("expected UTF-8 executable path"))?;
                    Node::File(render(exe).into_bytes())
                } else {
                    Node::Missing
                });
            }
            Kind::Hook(client) => {
                let predicate = |value: &Value| is_our_hook(value, *client);
                let body = text(node)?;
                if enable {
                    let element = hook_element(*client, exe)?;
                    if registry::array_entry("json", body, HOOK_ARRAY, &predicate)?.is_some() {
                        registry::array_replace("json", body, HOOK_ARRAY, &predicate, &element)?
                    } else {
                        registry::array_append("json", body, HOOK_ARRAY, &element)?
                    }
                } else {
                    let prune = r.created || r.created_parents.unwrap_or(false);
                    registry::array_remove("json", body, HOOK_ARRAY, &predicate, prune)?
                }
            }
        };
        let empty = edited.trim().is_empty()
            || (matches!(self.kind, Kind::Mcp(_))
                && serde_json::from_str::<Value>(&edited).is_ok_and(|v| {
                    v == json!({})
                        || v == json!({"mcpServers":{}})
                        || v == json!({"mcp":{"servers":{}}})
                        || v == json!({"mcp":{}})
                }))
            || (matches!(self.kind, Kind::Hook(_))
                && serde_json::from_str::<Value>(&edited).is_ok_and(|v| {
                    v == json!({})
                        || v == json!({"hooks":{}})
                        || v == json!({"hooks":{"PreToolUse":[]}})
                }));
        Ok(if !enable && r.created && empty {
            Node::Missing
        } else {
            Node::File(edited.into_bytes())
        })
    }
}
struct Plan {
    _lock: File,
    home: PathBuf,
    exe: PathBuf,
    targets: BTreeMap<String, Target>,
    clients: Vec<(Client, String, bool)>,
    inactive: bool,
    state: Node,
    manifest: Manifest,
    changes: Vec<Change>,
    notes: Vec<String>,
}
impl Plan {
    fn open() -> io::Result<Self> {
        let home = distribution::home()?;
        let lock = File::open(&home)?;
        lock.try_lock().map_err(io::Error::from)?;
        let link = home.join(".local/bin/puffkip");
        let current = env::current_exe()?;
        let exe = if link.canonicalize().ok() == Some(current.canonicalize()?) {
            link
        } else {
            crate::onboard::brew_link(&current).unwrap_or(current)
        };
        if exe.to_str().is_none() {
            return Err(io::Error::other("expected UTF-8 executable path"));
        }
        let state = changes::read(&home.join(STATE))?;
        let manifest: Manifest = if state == Node::Missing {
            Manifest {
                version: 1,
                entries: BTreeMap::new(),
            }
        } else {
            serde_json::from_str(text(&state)?)?
        };
        if manifest.version != 1 {
            return Err(io::Error::other("unsupported integrations manifest"));
        }
        let mut targets = BTreeMap::new();
        let mut clients = Vec::new();
        let default = home.join(".codex");
        let mut rows = vec![
            (
                Client::Claude,
                "claude",
                home.join(".claude.json"),
                home.join(".claude/CLAUDE.md"),
            ),
            (
                Client::Codex,
                "codex",
                default.join("config.toml"),
                default.join("AGENTS.md"),
            ),
            (
                Client::Opencode,
                "opencode",
                home.join(".config/opencode/opencode.json"),
                home.join(".config/opencode/AGENTS.md"),
            ),
            (
                Client::Pi,
                "pi",
                home.join(".pi/agent/mcp.json"),
                home.join(".pi/agent/AGENTS.md"),
            ),
        ];
        if let Some(profile) = env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .filter(|p| p != &default)
        {
            if !profile.is_absolute() || profile == Path::new("/") {
                return Err(io::Error::other("expected absolute CODEX_HOME"));
            }
            rows.push((
                Client::Codex,
                "codex-active",
                profile.join("config.toml"),
                profile.join("AGENTS.md"),
            ));
        }
        let agy = home.join(".gemini/config/mcp_config.json");
        let detected = home.join(".gemini/antigravity-cli").is_dir()
            || env::split_paths(&env::var_os("PATH").unwrap_or_default())
                .any(|p| p.join("agy").is_file());

        targets.insert(
            "agy.mcp".into(),
            Target {
                path: agy,
                kind: Kind::Mcp(Client::Agy),
            },
        );
        for (client, name, path, guide) in rows {
            let detected = name == "codex-active"
                || path.exists()
                || guide.parent().is_some_and(Path::is_dir)
                || env::split_paths(&env::var_os("PATH").unwrap_or_default())
                    .any(|p| p.join(name).is_file());
            clients.push((client, name.to_string(), detected));
            let hook = match client {
                Client::Claude => Some((
                    home.join(".claude/settings.json"),
                    Kind::Hook(Client::Claude),
                )),
                Client::Codex => path
                    .parent()
                    .map(|parent| (parent.join("hooks.json"), Kind::Hook(Client::Codex))),
                Client::Opencode => path.parent().map(|parent| {
                    (
                        parent.join("plugins/puffkip.js"),
                        Kind::Plugin(crate::hooks::opencode_plugin),
                    )
                }),
                Client::Pi => Some((
                    home.join(".pi/agent/extensions/puffkip.js"),
                    Kind::Plugin(|exe| crate::hooks::pi_extension("pi", exe)),
                )),
                _ => None,
            };
            targets.insert(
                format!("{name}.mcp"),
                Target {
                    path,
                    kind: Kind::Mcp(client),
                },
            );
            targets.insert(
                format!("{name}.instructions"),
                Target {
                    path: guide,
                    kind: Kind::Block(INSTRUCTION),
                },
            );
            if let Some((hook_path, kind)) = hook {
                targets.insert(
                    format!("{name}.hook"),
                    Target {
                        path: hook_path,
                        kind,
                    },
                );
            }
        }
        let omp = home.join(".omp/agent");
        let omp_detected = omp.is_dir()
            || env::split_paths(&env::var_os("PATH").unwrap_or_default())
                .any(|p| p.join("omp").is_file());
        clients.push((Client::Omp, "omp".into(), omp_detected));
        targets.insert(
            "omp.hook".into(),
            Target {
                path: omp.join("extensions/puffkip.js"),
                kind: Kind::Plugin(|exe| crate::hooks::pi_extension("omp", exe)),
            },
        );
        clients.push((Client::Agy, "agy".into(), detected));
        for (name, path, dest) in [
            (
                "claude",
                ".claude/skills/puffkip",
                "../../.agents/skills/puffkip",
            ),
            (
                "pi",
                ".pi/agent/skills/puffkip",
                "../../../.agents/skills/puffkip",
            ),
        ] {
            targets.insert(
                format!("{name}.link"),
                Target {
                    path: home.join(path),
                    kind: Kind::Link(dest.into()),
                },
            );
        }
        targets.insert(
            "shared.skill".into(),
            Target {
                path: home.join(".agents/skills/puffkip/SKILL.md"),
                kind: Kind::Skill,
            },
        );
        for tool in shims::MANAGED {
            targets.insert(
                format!("shim.{tool}"),
                Target {
                    path: home.join(DIR).join(tool),
                    kind: Kind::Link(exe.clone()),
                },
            );
        }
        for shell in ["bash", "zsh"] {
            targets.insert(
                format!("path.{shell}"),
                Target {
                    path: home.join(format!(".{shell}rc")),
                    kind: Kind::Block(PATH_BLOCK),
                },
            );
        }
        // An inactive profile is metadata only. Never resolve a path taken
        // from the manifest, even when uninstalling or repairing.
        let inactive = manifest.entries.iter().any(|(key, r)| {
            codex_active_key(key) && targets.get(key).is_none_or(|t| t.path != r.path)
        });
        if inactive {
            clients.retain(|(_, n, _)| n != "codex-active");
            targets.retain(|k, _| !k.starts_with("codex-active."));
        }
        for (key, r) in &manifest.entries {
            if inactive && codex_active_key(key) {
                continue;
            }
            if targets.get(key).is_none_or(|t| t.path != r.path) {
                return Err(io::Error::other(format!(
                    "unexpected target for {key}, restore the original HOME and CODEX_HOME"
                )));
            }
        }
        Ok(Self {
            _lock: lock,
            home,
            exe,
            targets,
            clients,
            inactive,
            state,
            manifest,
            changes: vec![],
            notes: if inactive {
                vec!["Skipped inactive codex-active profile · restore the original CODEX_HOME to manage it".into()]
            } else {
                vec![]
            },
        })
    }
    fn change(
        &mut self,
        key: &str,
        enable: bool,
        adopt: bool,
        host: Option<&str>,
    ) -> io::Result<()> {
        if self.inactive && key.starts_with("codex-active.") {
            return Ok(());
        }
        if !self.targets.contains_key(key) {
            return Err(io::Error::other(format!(
                "{key} is not available for this client"
            )));
        }
        let target = &self.targets[key];
        let old = self.manifest.entries.get(key);
        if !enable && old.is_none() {
            return Ok(());
        }
        let before = changes::read(&target.path)?;
        let actual = target
            .observed(&before)
            .map_err(|e| io::Error::other(format!("{key}: {e}")))?;
        if let (Some(rec), Some(hash)) = (old, &actual)
            && &rec.hash != hash
        {
            return Err(io::Error::other(format!("{key} was edited, preserving it")));
        }
        let created_parents = if matches!(target.kind, Kind::Hook(_)) {
            Some(
                before == Node::Missing
                    || !registry::array_present("json", text(&before)?, HOOK_ARRAY)?,
            )
        } else {
            None
        };
        let mut record = Record {
            path: target.path.clone(),
            created: before == Node::Missing,
            hash: String::new(),
            newline: matches!(target.kind, Kind::Block(_))
                && !text(&before)?.is_empty()
                && !text(&before)?.ends_with('\n'),
            host: if matches!(target.kind, Kind::Mcp(_)) {
                host.map(str::to_owned)
            } else {
                None
            },
            created_parents,
        };
        if let Some(rec) = old {
            if actual.is_some() {
                record.created = rec.created;
                record.newline = rec.newline;
                record.created_parents = rec.created_parents;
            }
            if record.host.is_none() {
                record.host.clone_from(&rec.host)
            }
        }
        let (after, action) = if enable {
            if matches!(target.kind, Kind::Mcp(_)) {
                setup::validate_host(record.host.as_deref().unwrap_or_default())?;
            }
            let expected = target.render(&Node::Missing, &self.exe, &record, true)?;
            record.hash = target
                .observed(&expected)?
                .ok_or_else(|| io::Error::other("failed to encode target"))?;
            if actual.as_ref() == Some(&record.hash) {
                if old.is_some() {
                    return Ok(());
                }
                if !adopt || key.starts_with("shim.") || matches!(target.kind, Kind::Block(_)) {
                    return Err(io::Error::other(format!(
                        "{key} already exists, review exact R11 entries with --adopt --yes"
                    )));
                }
                if key == "shared.skill" {
                    let path = self.home.join(".config/puffkip/setup-state.json");
                    if path.try_exists()? {
                        let before = changes::read(&path)?;
                        let mut v: Value = serde_json::from_str(text(&before)?)?;
                        let field = ".agents/skills/puffkip/SKILL.md";
                        if v["version"] != 1 {
                            return Err(io::Error::other("unknown setup manifest version"));
                        }
                        if let Some(files) = v["files"].as_object_mut()
                            && files.contains_key(field)
                        {
                            if files[field] != record.hash {
                                return Err(io::Error::other("setup skill digest differs"));
                            }
                            files.remove(field);
                            self.changes.push(Change {
                                path,
                                before,
                                after: Node::File(serde_json::to_vec_pretty(&v)?),
                            });
                        }
                    }
                }
                (before.clone(), "Adopt")
            } else {
                if actual.is_some() && old.is_none() {
                    return Err(io::Error::other(format!(
                        "{key} differs, preserving existing content"
                    )));
                }
                (
                    target.render(&before, &self.exe, &record, true)?,
                    if old.is_some() { "Repair" } else { "Enable" },
                )
            }
        } else {
            (
                if actual.is_none() {
                    before.clone()
                } else {
                    target.render(&before, &self.exe, &record, false)?
                },
                "Disable",
            )
        };
        if enable {
            self.manifest.entries.insert(key.to_string(), record);
        } else {
            self.manifest.entries.remove(key);
        }
        self.notes
            .push(format!("{action} {key}  {}", target.path.display()));
        if enable
            && matches!(key, "codex.hook" | "codex-active.hook")
            && !self.notes.iter().any(|note| note == CODEX_HOOK_NOTE)
        {
            self.notes.push(CODEX_HOOK_NOTE.to_owned());
        }
        if before != after {
            self.changes.push(Change {
                path: target.path.clone(),
                before,
                after,
            })
        }
        Ok(())
    }
    /// Add the manifest change. New entries are recorded before their files
    /// change, so a crash leaves an entry to repair, never an untracked one.
    fn record_manifest(&mut self) -> io::Result<()> {
        let after = if self.manifest.entries.is_empty() {
            Node::Missing
        } else {
            Node::File(serde_json::to_vec_pretty(&self.manifest)?)
        };
        if self.state == after {
            return Ok(());
        }
        let known: BTreeMap<String, Record> = match &self.state {
            Node::Missing => BTreeMap::new(),
            state => serde_json::from_str::<Manifest>(text(state)?)?.entries,
        };
        let adds = self.manifest.entries.keys().any(|k| !known.contains_key(k));
        let at = if adds { 0 } else { self.changes.len() };
        self.changes.insert(
            at,
            Change {
                path: self.home.join(STATE),
                before: self.state.clone(),
                after,
            },
        );
        Ok(())
    }
    fn finish(mut self, apply: bool, json: bool) -> io::Result<i32> {
        if self.notes.is_empty() {
            self.notes.push("No changes".into())
        }
        self.record_manifest()?;
        if apply {
            changes::commit(&self.changes)?
        }
        if json {
            println!("{}", json!({"applied":apply,"changes":self.notes}))
        } else {
            println!(
                "{}\n{}",
                if apply {
                    "Applied"
                } else {
                    "Preview only · use --yes to apply"
                },
                self.notes.join("\n")
            )
        }
        Ok(0)
    }
}

fn host_id(explicit: Option<&str>) -> io::Result<String> {
    let supplied = explicit.map(setup::validate_host).transpose()?;
    match setup::local_daemon_host(None) {
        Ok(actual) if supplied.as_ref().is_some_and(|id| id != &actual) => {
            Err(io::Error::other("host differs from local daemon"))
        }
        Ok(actual) => Ok(actual),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            supplied.ok_or_else(|| {
                io::Error::other("start the local daemon or supply --host from this host's status")
            })
        }
        Err(e) => Err(e),
    }
}
impl Plan {
    fn status(&self, key: &str) -> &'static str {
        let t = &self.targets[key];
        let actual = changes::read(&t.path).and_then(|n| t.observed(&n));
        match (self.manifest.entries.get(key), actual) {
            (_, Err(_)) => "inspect",
            (None, Ok(None)) => "off",
            (None, Ok(Some(_))) => "unmanaged",
            (Some(_), Ok(None)) => "missing",
            (Some(r), Ok(Some(hash))) if hash != r.hash => "edited",
            (Some(r), _)
                if matches!(
                    t.kind,
                    Kind::Mcp(_) | Kind::Link(_) | Kind::Hook(_) | Kind::Plugin(_)
                ) && t
                    .render(&Node::Missing, &self.exe, r, true)
                    .and_then(|n| t.observed(&n))
                    .ok()
                    .flatten()
                    .as_ref()
                    != Some(&r.hash) =>
            {
                "stale"
            }
            _ => "managed",
        }
    }
    fn lines(&self) -> Vec<String> {
        let mut list = self.notes.clone();
        for (_, name, detected) in &self.clients {
            if name == "omp" {
                list.push(format!(
                    "omp · {} · hook {}",
                    if *detected { "detected" } else { "absent" },
                    self.status("omp.hook")
                ));
                continue;
            }
            if name == "agy" {
                list.push(format!(
                    "agy · Antigravity CLI · {} · MCP {} · shared skill {}",
                    if *detected { "detected" } else { "absent" },
                    self.status("agy.mcp"),
                    self.status("shared.skill")
                ));
                continue;
            }
            let link = format!("{name}.link");
            let hook = format!("{name}.hook");
            list.push(format!(
                "{name} · {} · MCP {} · instructions {}{}{}",
                if *detected { "detected" } else { "absent" },
                self.status(&format!("{name}.mcp")),
                self.status(&format!("{name}.instructions")),
                if self.targets.contains_key(&link) {
                    format!(" · link {}", self.status(&link))
                } else {
                    String::new()
                },
                if self.targets.contains_key(&hook) {
                    format!(" · hook {}", self.status(&hook))
                } else {
                    String::new()
                }
            ));
        }
        list.push(format!("Shared skill · {}", self.status("shared.skill")));
        let dir = self.home.join(DIR);
        for tool in shims::MANAGED {
            let status = self.status(&format!("shim.{tool}"));
            let first = env::split_paths(&env::var_os("PATH").unwrap_or_default())
                .find(|p| p.join(tool).is_file());
            list.push(format!(
                "{tool} · {status}{}",
                if status != "managed" {
                    ""
                } else if first.as_ref() == Some(&dir) {
                    " · on PATH"
                } else {
                    " · inactive on PATH"
                }
            ))
        }
        for shell in ["bash", "zsh"] {
            list.push(format!(
                "{shell} PATH · {}",
                self.status(&format!("path.{shell}"))
            ))
        }
        list
    }
    fn client_needed(&self, name: &str) -> bool {
        self.manifest.entries.contains_key(&format!("{name}.mcp"))
            || self.manifest.entries.contains_key(&format!("{name}.hook"))
    }
    fn select(
        &mut self,
        names: &[String],
        instructions: bool,
        hooks: bool,
        enable: bool,
        adopt: bool,
        host: Option<&str>,
    ) -> io::Result<()> {
        let resolved = if enable && !instructions && !hooks && !names.is_empty() {
            Some(host_id(host)?)
        } else {
            None
        };
        for name in names {
            if instructions {
                self.change(&format!("{name}.instructions"), enable, false, None)?;
                continue;
            }
            if hooks {
                self.change(&format!("{name}.hook"), enable, adopt, None)?;
            } else {
                self.change(&format!("{name}.mcp"), enable, adopt, resolved.as_deref())?;
            }
            let link = format!("{name}.link");
            if self.targets.contains_key(&link) {
                let needed = self.client_needed(name);
                self.change(&link, needed, adopt, None)?;
            }
        }
        if !instructions && !names.is_empty() {
            let needed = self
                .manifest
                .entries
                .keys()
                .any(|k| k.ends_with(".mcp") || k.ends_with(".hook"));
            if enable || !needed {
                self.change("shared.skill", needed, adopt, None)?;
            }
        }
        Ok(())
    }
    fn shim_plan(&mut self, profile: Option<Profile>, shell: Option<&str>) -> io::Result<()> {
        for tool in shims::MANAGED {
            let enable = match profile {
                Some(Profile::Standard) => shims::STANDARD_LINKS.contains(tool),
                Some(Profile::Extended) => true,
                None => false,
            };
            self.change(&format!("shim.{tool}"), enable, false, None)?;
        }
        for name in ["bash", "zsh"] {
            if profile.is_none() || shell == Some(name) {
                self.change(&format!("path.{name}"), profile.is_some(), false, None)?;
            }
        }
        Ok(())
    }
}
pub fn coverage() -> io::Result<Vec<String>> {
    Ok(Plan::open()?.lines())
}
pub fn diagnostics() -> io::Result<Vec<String>> {
    let plan = Plan::open()?;
    let mut lines = plan.lines();
    for target in plan.targets.values() {
        if let Err(e) = changes::read(&target.path) {
            let msg = e.to_string();
            if !lines.contains(&msg) {
                lines.push(msg)
            }
        }
    }
    Ok(lines)
}
fn list(json: bool) -> io::Result<i32> {
    let lines = diagnostics()?;
    if json {
        println!("{}", json!({"integrations":lines}))
    } else {
        println!("{}", lines.join("\n"))
    }
    Ok(0)
}
pub fn execute(cmd: Command, json: bool) -> io::Result<i32> {
    let (selection, enable, adopt, host) = match cmd {
        Command::List => return list(json),
        Command::Enable {
            selection,
            adopt,
            host,
        } => (selection, true, adopt, host),
        Command::Disable(s) => (s, false, false, None),
    };
    if enable {
        crate::onboard::require_single()?;
    }
    let mut plan = Plan::open()?;
    if selection.hooks && selection.client == Client::Agy {
        return Err(io::Error::other("hooks are not available for agy yet"));
    }
    if !selection.hooks && selection.client == Client::Omp {
        return Err(io::Error::other("omp supports only --hooks"));
    }
    if selection.client == Client::Agy && selection.instructions {
        return Err(io::Error::other(
            "agy uses the shared skill, no instruction file",
        ));
    }
    let names = plan
        .clients
        .iter()
        .filter(|(c, name, detected)| {
            if selection.hooks {
                let installed = plan.manifest.entries.contains_key(&format!("{name}.hook"));
                plan.targets.contains_key(&format!("{name}.hook"))
                    && if selection.client == Client::All {
                        // Removal also covers clients that are no longer detected.
                        *detected || (!enable && installed)
                    } else {
                        selection.client == *c
                    }
            } else {
                selection.client == *c
                    || (selection.client == Client::All
                        && *c != Client::Omp
                        && (*c != Client::Agy || (!enable && !selection.instructions)))
            }
        })
        .map(|(_, n, _)| n.clone())
        .collect::<Vec<_>>();
    plan.select(
        &names,
        selection.instructions,
        selection.hooks,
        enable,
        adopt,
        host.as_deref(),
    )?;
    plan.finish(selection.confirm.yes, json)
}
pub fn shim_command(cmd: ShimCommand, json: bool) -> io::Result<i32> {
    let (profile, shell, confirm) = match cmd {
        ShimCommand::List => return list(json),
        ShimCommand::Path => return crate::herdr::shim_path(json),
        ShimCommand::Exec { argv } => return shims::exec(argv),
        ShimCommand::Enable {
            profile,
            shell,
            confirm,
        } => (Some(profile), shell, confirm),
        ShimCommand::Disable(c) => (None, None, c),
    };
    if profile.is_some() {
        crate::onboard::require_single()?;
    }
    let mut plan = Plan::open()?;
    plan.shim_plan(profile, shell.as_deref())?;
    plan.finish(confirm.yes, json)
}
fn ask(question: &str) -> io::Result<bool> {
    eprint!("{question} [y/N] ");
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}
pub fn wizard(options: setup::Options, json: bool) -> io::Result<i32> {
    crate::onboard::require_single()?;
    let interactive = !json
        && !options.non_interactive
        && !options.yes
        && !options.dry_run
        && io::stdin().is_terminal()
        && io::stderr().is_terminal();
    let mut plan = Plan::open()?;
    let mut names = Vec::new();
    let mut instructions = Vec::new();
    let mut hook_names = Vec::new();
    let mut adopt = options.adopt;
    let mut host = options.host.clone();
    let offline = host.is_none()
        && match setup::local_daemon_host(None) {
            Ok(id) => {
                host = Some(id);
                false
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                true
            }
            Err(e) => return Err(e),
        };
    if interactive && !options.auto {
        let shell_env = env::var("SHELL").unwrap_or_default();
        let shell = shell_env
            .rsplit('/')
            .next()
            .filter(|s| matches!(*s, "bash" | "zsh"));
        let clients = plan
            .clients
            .iter()
            .filter(|(c, _, _)| *c != Client::Omp)
            .map(|(_, n, d)| (n.clone(), *d))
            .collect::<Vec<_>>();
        let Some(opts) = crate::menu::choose(&clients, offline, shell)? else {
            return Ok(0);
        };
        names = opts.clients;
        instructions = opts.instructions;
        adopt |= opts.adopt;
        let detected_hooks = plan
            .clients
            .iter()
            .filter(|(_, name, detected)| {
                *detected && plan.targets.contains_key(&format!("{name}.hook"))
            })
            .map(|(_, n, _)| n.clone())
            .collect::<Vec<_>>();
        if !detected_hooks.is_empty()
            && ask(
                "Install agent hooks for detected clients? They queue recognized shell builds through puffkip run.",
            )?
        {
            hook_names = detected_hooks;
        }
        if let Some(profile) = opts.shims {
            plan.shim_plan(
                Some(if profile.eq_ignore_ascii_case("extended") {
                    Profile::Extended
                } else {
                    Profile::Standard
                }),
                shell.filter(|_| opts.path),
            )?;
        }
        if offline && (opts.start || !names.is_empty()) {
            use crate::service::{self, Action};
            service::execute(Action::Start, true, false)?;
            if ask(
                "Install and start this user service now? This is separate from integration changes.",
            )? {
                service::execute(Action::Start, false, false)?;
                for _ in 0..50 {
                    if let Ok(id) = setup::local_daemon_host(None) {
                        host = Some(id);
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100))
                }
                if host.is_none() {
                    return Err(io::Error::other(
                        "service started but socket unavailable, check service status before retrying setup",
                    ));
                }
            } else if !names.is_empty() {
                return Ok(0);
            }
        }
    } else {
        if options.auto {
            names = plan
                .clients
                .iter()
                .filter(|(c, _, d)| *d && !matches!(c, Client::Agy | Client::Omp))
                .map(|(_, n, _)| n.clone())
                .collect();
        }
        if !json {
            println!(
                "Puffkip · local setup\n{}\nUse integrations enable CLIENT --instructions to opt in separately.",
                plan.lines().join("\n")
            )
        }
        if offline {
            plan.notes.push("Local host unavailable · preview with puffkip service start --dry-run, then start the user service or run puffkip daemon".into());
            if !options.yes || options.dry_run {
                for name in &names {
                    plan.notes.push(format!(
                        "Pending local host · {name} MCP and shared skill  {}",
                        plan.targets[&format!("{name}.mcp")].path.display()
                    ))
                }
                return plan.finish(false, json);
            }
        }
    }
    plan.select(&names, false, false, true, adopt, host.as_deref())?;
    plan.select(&instructions, true, false, true, false, None)?;
    if !hook_names.is_empty() {
        plan.select(&hook_names, false, true, true, adopt, None)?;
    }
    let apply = options.yes
        || if interactive && !plan.notes.is_empty() {
            eprintln!("Review these changes\n{}", plan.notes.join("\n"));
            ask("Apply all selected changes?")?
        } else {
            false
        };
    plan.finish(apply && !options.dry_run, json)
}
fn profile_name(profile: Profile) -> &'static str {
    if profile == Profile::Standard {
        "standard"
    } else {
        "extended"
    }
}
fn profile_tools(profile: Profile) -> &'static [&'static str] {
    if profile == Profile::Standard {
        shims::STANDARD_LINKS
    } else {
        shims::MANAGED
    }
}
fn project_files(plan: &mut Plan, cwd: &Path, repair: bool) -> io::Result<()> {
    let script = cwd.join(ACTIVATE_PATH);
    let marker = cwd.join(MARKER_PATH);
    let current_script = changes::read(&script)?;
    let current_marker = changes::read(&marker)?;
    let script_file = Node::File(ACTIVATE.as_bytes().to_vec());
    let marker_file = Node::File(MARKER.as_bytes().to_vec());
    let script_exact = current_script == script_file;
    let marker_exact = current_marker == marker_file;
    if repair {
        if marker_exact && current_script == Node::Missing {
            plan.changes.push(Change {
                path: script,
                before: Node::Missing,
                after: script_file,
            });
            plan.notes
                .push(format!("Restore project activation {ACTIVATE_PATH}"));
            return Ok(());
        }
        if marker_exact && script_exact {
            return Ok(());
        }
        if current_marker == Node::Missing && current_script == Node::Missing {
            return Ok(());
        }
        return Err(io::Error::other(format!(
            "project activation marker or script is not managed or differs, preserving existing {ACTIVATE_PATH} and {MARKER_PATH}"
        )));
    }
    if current_script == Node::Missing && current_marker == Node::Missing {
        plan.changes.push(Change {
            path: marker,
            before: Node::Missing,
            after: marker_file,
        });
        plan.changes.push(Change {
            path: script,
            before: Node::Missing,
            after: script_file,
        });
        plan.notes
            .push(format!("Enable project marker {MARKER_PATH}"));
        plan.notes
            .push(format!("Enable project activation {ACTIVATE_PATH}"));
        return Ok(());
    }
    if script_exact && marker_exact {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "project activation is partial or differs, preserving existing {ACTIVATE_PATH} and {MARKER_PATH}"
    )))
}
fn manual_recipes(profile: Profile) -> Vec<String> {
    let p = profile_name(profile);
    let mut recipes = vec![
        "puffkip agent -- <agent>".into(),
        "puffkip herdr run -- <agent>".into(),
        "puffkip shims exec -- <command>".into(),
        "export PATH=\"$(puffkip shims path)${PATH:+:$PATH}\"".into(),
    ];
    for shell in ["bash", "zsh"] {
        recipes.push(format!("puffkip shims enable {p} --shell {shell} --yes"));
    }
    recipes
}
fn validate_agents_scope(scope: &str, shell: Option<&str>) -> io::Result<()> {
    if scope == "global" && !matches!(shell, Some("bash" | "zsh")) {
        return Err(io::Error::other(
            "global scope requires --shell bash or zsh",
        ));
    }
    Ok(())
}
fn manual_agents(profile: Profile, json: bool) -> io::Result<i32> {
    let recipes = manual_recipes(profile);
    if json {
        println!(
            "{}",
            json!({"applied":false,"scope":"manual","profile":profile_name(profile),"changes":[],"recipes":recipes})
        );
    } else {
        println!(
            "Manual agent setup · no files changed\n{}",
            recipes.join("\n")
        );
    }
    Ok(0)
}
fn agents_configure(
    mut plan: Plan,
    scope: &str,
    shell: Option<&str>,
    profile: Profile,
    repair: bool,
    cwd: Option<&Path>,
) -> io::Result<Plan> {
    let shell_key = shell.map(|s| format!("path.{s}"));
    if repair {
        let keys = plan.manifest.entries.keys().cloned().collect::<Vec<_>>();
        for key in keys {
            let relevant = key.starts_with("shim.")
                || (scope == "global" && shell_key.as_deref() == Some(key.as_str()));
            if relevant {
                plan.change(&key, true, false, None)?;
            }
        }
    } else {
        for &tool in profile_tools(profile) {
            plan.change(&format!("shim.{tool}"), true, false, None)?;
        }
        if let Some(key) = &shell_key {
            plan.change(key, true, false, None)?;
        }
    }
    if scope == "project"
        && let Some(cwd) = cwd
    {
        project_files(&mut plan, cwd, repair)?;
    }
    if plan.notes.is_empty() {
        plan.notes.push("No changes".into());
    }
    let home = plan.home.display().to_string();
    for note in &mut plan.notes {
        *note = note.replace(&home, "~");
    }
    let mut notes = if scope == "project" {
        vec![
            format!(
                "Disclosure · project scope uses shared managed shim links in ~/{DIR} · other projects and shells share them"
            ),
            "Disclosure · project scope leaves shell rc files, MCP registrations and instruction files unchanged".into(),
            "Activation · source .puffkip/activate.sh from bash or zsh in this project; it prepends only the path verified by 'puffkip shims path' and is safe to source repeatedly".into(),
        ]
    } else {
        let mut lines = vec![format!(
            "Disclosure · global scope changes only managed shims and the ~/.{}rc PATH block · no instruction or MCP entries are changed",
            shell.unwrap_or("selected")
        )];
        if profile == Profile::Standard {
            lines.push("Disclosure · standard profile adds Standard shims and keeps any broader managed profile in place".into());
        }
        lines
    };
    if repair {
        notes.push("Repair · restores missing managed entries only; edited, differing or unowned files are never overwritten".into());
    }
    notes.append(&mut plan.notes);
    plan.notes = notes;
    Ok(plan)
}
pub(crate) fn agents_plan(
    scope: &str,
    shell: Option<&str>,
    profile: Profile,
    apply: bool,
    json: bool,
    repair: bool,
) -> io::Result<i32> {
    if scope == "manual" {
        return manual_agents(profile, json);
    }
    if !matches!(scope, "global" | "project") {
        return Err(io::Error::other("expected scope manual, global or project"));
    }
    validate_agents_scope(scope, shell)?;
    if apply {
        crate::onboard::require_single()?;
    }
    let plan = Plan::open()?;
    let cwd = (scope == "project").then(env::current_dir).transpose()?;
    let plan = agents_configure(plan, scope, shell, profile, repair, cwd.as_deref())?;
    plan.finish(apply, json)
}
pub fn repair(apply: bool, json: bool) -> io::Result<i32> {
    if apply {
        crate::onboard::require_single()?;
    }
    let mut plan = Plan::open()?;
    for key in plan.manifest.entries.keys().cloned().collect::<Vec<_>>() {
        plan.change(&key, true, false, None)?;
    }
    plan.finish(apply, json)
}
pub fn cleanup(apply: bool) -> io::Result<()> {
    let mut plan = Plan::open()?;
    if plan.inactive && apply {
        return Err(io::Error::other(
            "restore the original CODEX_HOME before uninstalling to remove its registrations",
        ));
    }
    for key in plan.manifest.entries.keys().cloned().collect::<Vec<_>>() {
        plan.change(&key, false, false, None)?;
    }
    plan.finish(apply, false)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn plan_for(home: &Path, exe: &Path, manifest: Manifest, state: Node) -> Plan {
        let mut targets = BTreeMap::new();
        for &tool in shims::MANAGED {
            let path = home.join(DIR).join(tool);
            targets.insert(
                format!("shim.{tool}"),
                Target {
                    path,
                    kind: Kind::Link(exe.to_path_buf()),
                },
            );
        }
        for shell in ["bash", "zsh"] {
            let path = home.join(format!(".{shell}rc"));
            targets.insert(
                format!("path.{shell}"),
                Target {
                    path,
                    kind: Kind::Block(PATH_BLOCK),
                },
            );
        }
        Plan {
            _lock: File::open(home).unwrap(),
            home: home.to_path_buf(),
            exe: exe.to_path_buf(),
            targets,
            clients: vec![],
            inactive: false,
            state,
            manifest,
            changes: vec![],
            notes: vec![],
        }
    }
    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let (home, cwd) = (dir.path().join("home"), dir.path().join("project"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let exe = dir.path().join("puffkip");
        std::fs::write(&exe, b"synthetic").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, home, cwd, exe)
    }
    fn empty_manifest() -> Manifest {
        Manifest {
            version: 1,
            entries: BTreeMap::new(),
        }
    }
    fn loaded_plan(home: &Path, exe: &Path) -> Plan {
        let state = changes::read(&home.join(STATE)).unwrap();
        let manifest: Manifest = serde_json::from_str(text(&state).unwrap()).unwrap();
        plan_for(home, exe, manifest, state)
    }
    #[test]
    fn owned_hooks_are_recognized_by_their_program() {
        for command in [
            "\"/home/a b/.local/bin/puffkip\" hook claude 2>/dev/null || true",
            "/opt/puffkip-0.23.0-ab hook claude",
        ] {
            assert!(runs_our_hook(command, "claude"), "{command}");
            assert!(!runs_our_hook(command, "codex"), "{command}");
        }
        for command in [
            "/home/puffkip-project/guard hook claude",
            "\"/home/puffkip/guard\" hook claude",
            "echo puffkip hook claude",
            "\"/opt/puffkip hook claude",
            "puffkip",
            "",
        ] {
            assert!(!runs_our_hook(command, "claude"), "{command}");
        }
    }
    #[test]
    fn manifest_is_written_before_new_files_and_after_removed_ones() {
        let (_dir, home, _cwd, exe) = fixture();
        let state = home.join(STATE);
        let mut plan = plan_for(&home, &exe, empty_manifest(), Node::Missing);
        plan.change("shim.cargo", true, false, None).unwrap();
        plan.record_manifest().unwrap();
        assert_eq!(plan.changes.len(), 2);
        assert_eq!(plan.changes[0].path, state);
        changes::commit(&plan.changes).unwrap();

        let mut plan = loaded_plan(&home, &exe);
        plan.change("shim.cargo", false, false, None).unwrap();
        plan.record_manifest().unwrap();
        assert_eq!(plan.changes.len(), 2);
        assert_eq!(plan.changes[1].path, state);
        changes::commit(&plan.changes).unwrap();
        assert_eq!(changes::read(&state).unwrap(), Node::Missing);
    }
    #[test]
    fn manual_recipes_and_global_shell_validation_are_explicit() {
        let recipes = manual_recipes(Profile::Standard);
        assert!(
            recipes
                .iter()
                .any(|r| r.contains("puffkip agent -- <agent>"))
        );
        assert!(recipes.iter().any(|r| r.contains("puffkip shims path")));
        assert!(ACTIVATE.contains("\":$_puffkip_shims:\"*) ;;"));
        assert!(!ACTIVATE.contains("*\":$_puffkip_shims:\"*"));
        assert!(validate_agents_scope("global", None).is_err());
        assert!(validate_agents_scope("global", Some("fish")).is_err());
        assert!(validate_agents_scope("global", Some("zsh")).is_ok());
        assert!(validate_agents_scope("project", None).is_ok());
        assert!(agents_plan("other", None, Profile::Standard, false, true, false).is_err());
    }
    #[test]
    fn project_setup_writes_shared_links_and_marker_without_rc_or_global_state_paths() {
        let (_dir, home, cwd, exe) = fixture();
        let mut manifest = empty_manifest();
        manifest.entries.insert(
            "shim.node".into(),
            Record {
                path: home.join(DIR).join("node"),
                hash: "keep".into(),
                created: false,
                newline: false,
                host: None,
                created_parents: None,
            },
        );
        let plan = plan_for(&home, &exe, manifest, Node::Missing);
        let plan =
            agents_configure(plan, "project", None, Profile::Standard, false, Some(&cwd)).unwrap();
        assert!(
            plan.notes
                .iter()
                .any(|n| n.contains("shared managed shim links"))
        );
        assert!(
            !plan
                .notes
                .iter()
                .any(|n| n.contains(&home.display().to_string()))
        );
        assert!(plan.manifest.entries.contains_key("shim.node"));
        assert!(
            !plan
                .manifest
                .entries
                .keys()
                .any(|k| k.starts_with("project."))
        );
        plan.finish(true, true).unwrap();
        assert!(
            std::fs::symlink_metadata(home.join(DIR).join("pnpm"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!home.join(DIR).join("rustc").exists());
        assert_eq!(
            std::fs::read_to_string(cwd.join(ACTIVATE_PATH)).unwrap(),
            ACTIVATE
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join(MARKER_PATH)).unwrap(),
            MARKER
        );
        assert!(
            ACTIVATE.contains("source .puffkip/activate.sh")
                && ACTIVATE.contains("puffkip shims path")
        );
        assert!(!home.join(".zshrc").exists() && !home.join(".bashrc").exists());
        let state = std::fs::read_to_string(home.join(STATE)).unwrap();
        assert!(state.contains("shim.node"));
        assert!(
            !state.contains("activate")
                && !state.contains("project.")
                && !state.contains(&cwd.display().to_string())
        );
    }
    #[test]
    fn global_setup_only_manages_selected_shell_and_shims() {
        let (_dir, home, _cwd, exe) = fixture();
        std::fs::write(home.join(".zshrc"), "KEEP=1\n").unwrap();
        let plan = plan_for(&home, &exe, empty_manifest(), Node::Missing);
        let plan =
            agents_configure(plan, "global", Some("zsh"), Profile::Standard, false, None).unwrap();
        assert!(
            plan.notes
                .iter()
                .any(|n| n.contains("keeps any broader managed profile"))
        );
        assert!(
            !plan
                .notes
                .iter()
                .any(|n| n.contains(&home.display().to_string()))
        );
        assert!(plan.notes.iter().any(|n| n.contains("~/.zshrc")));
        plan.finish(true, true).unwrap();
        let rc = std::fs::read_to_string(home.join(".zshrc")).unwrap();
        assert!(rc.starts_with("KEEP=1\n") && rc.contains("# puffkip shims begin"));
        assert!(!home.join(".bashrc").exists());
        assert!(
            std::fs::symlink_metadata(home.join(DIR).join("pnpm"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let state = std::fs::read_to_string(home.join(STATE)).unwrap();
        assert!(!state.contains("instructions") && !state.contains(".mcp"));
    }
    #[test]
    fn project_refuses_unowned_differing_and_symlink_activation_and_marker() {
        let (_dir, home, cwd, exe) = fixture();
        let activate = cwd.join(ACTIVATE_PATH);
        let marker = cwd.join(MARKER_PATH);
        std::fs::create_dir_all(activate.parent().unwrap()).unwrap();
        std::fs::write(&activate, "user owned\n").unwrap();
        let plan = plan_for(&home, &exe, empty_manifest(), Node::Missing);
        assert!(
            agents_configure(plan, "project", None, Profile::Standard, false, Some(&cwd)).is_err()
        );
        assert_eq!(std::fs::read_to_string(&activate).unwrap(), "user owned\n");
        assert!(!marker.exists() && !home.join(DIR).join("pnpm").exists());
        std::fs::remove_file(&activate).unwrap();
        std::fs::write(cwd.join("target"), "outside\n").unwrap();
        symlink("target", &activate).unwrap();
        let plan = plan_for(&home, &exe, empty_manifest(), Node::Missing);
        assert!(
            agents_configure(plan, "project", None, Profile::Standard, false, Some(&cwd)).is_err()
        );
        assert!(
            std::fs::symlink_metadata(&activate)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!marker.exists() && !home.join(DIR).join("pnpm").exists());
        std::fs::remove_file(&activate).unwrap();
        std::fs::write(&marker, "foreign marker\n").unwrap();
        let plan = plan_for(&home, &exe, empty_manifest(), Node::Missing);
        assert!(
            agents_configure(plan, "project", None, Profile::Standard, false, Some(&cwd)).is_err()
        );
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "foreign marker\n"
        );
        assert!(!activate.exists() && !home.join(DIR).join("pnpm").exists());
        std::fs::write(&marker, MARKER).unwrap();
        let plan = plan_for(&home, &exe, empty_manifest(), Node::Missing);
        assert!(
            agents_configure(plan, "project", None, Profile::Standard, false, Some(&cwd)).is_err()
        );
        assert!(!activate.exists());
    }
    #[test]
    fn repair_restores_missing_script_only_with_exact_marker_and_preserves_foreign_files() {
        let (_dir, home, cwd, exe) = fixture();
        let plan = plan_for(&home, &exe, empty_manifest(), Node::Missing);
        agents_configure(plan, "project", None, Profile::Standard, false, Some(&cwd))
            .unwrap()
            .finish(true, true)
            .unwrap();
        let marker = cwd.join(MARKER_PATH);
        let script = cwd.join(ACTIVATE_PATH);
        std::fs::remove_file(home.join(DIR).join("pnpm")).unwrap();
        std::fs::remove_file(&script).unwrap();
        let plan = agents_configure(
            loaded_plan(&home, &exe),
            "project",
            None,
            Profile::Standard,
            false,
            Some(&cwd),
        );
        assert!(plan.is_err() && !script.exists());
        let plan = agents_configure(
            loaded_plan(&home, &exe),
            "project",
            None,
            Profile::Extended,
            true,
            Some(&cwd),
        )
        .unwrap();
        assert!(
            plan.notes
                .iter()
                .any(|n| n.contains("missing managed entries only"))
        );
        assert!(
            plan.notes
                .iter()
                .any(|n| n.contains("Restore project activation"))
        );
        assert!(
            !plan
                .notes
                .iter()
                .any(|n| n.contains(&home.display().to_string()))
        );
        plan.finish(true, true).unwrap();
        assert!(
            std::fs::symlink_metadata(home.join(DIR).join("pnpm"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&script).unwrap(), ACTIVATE);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), MARKER);
        assert!(!home.join(DIR).join("rustc").exists());
        std::fs::write(&marker, "foreign marker\n").unwrap();
        std::fs::remove_file(&script).unwrap();
        assert!(
            agents_configure(
                loaded_plan(&home, &exe),
                "project",
                None,
                Profile::Standard,
                true,
                Some(&cwd)
            )
            .is_err()
        );
        assert!(
            !script.exists() && std::fs::read_to_string(&marker).unwrap() == "foreign marker\n"
        );
        std::fs::write(&marker, MARKER).unwrap();
        std::fs::write(&script, "user edit\n").unwrap();
        assert!(
            agents_configure(
                loaded_plan(&home, &exe),
                "project",
                None,
                Profile::Standard,
                true,
                Some(&cwd)
            )
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "user edit\n");
    }
}
