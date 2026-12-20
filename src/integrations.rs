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
const DIR: &str = ".local/share/puffkip/shims";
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

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
pub enum Client {
    #[value(alias = "claude-code")]
    Claude,
    Codex,
    Opencode,
    Pi,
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
#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum Profile {
    /// pnpm, cargo, tsc, vite, vitest, docker and docker-compose.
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
            Kind::Skill => Some(digest(text(node)?)),
            Kind::Block(block) => {
                let body = text(node)?;
                block_range(body, block)?.map(|range| digest(&body[range]))
            }
            Kind::Mcp(client) => {
                let (fmt, s) = section(*client);
                registry::entry(fmt, text(node)?, s, "puffkip")?.map(|v| digest(v.to_string()))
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
        };
        let empty = edited.trim().is_empty()
            || (matches!(self.kind, Kind::Mcp(_))
                && serde_json::from_str::<Value>(&edited).is_ok_and(|v| {
                    v == json!({})
                        || v == json!({"mcpServers":{}})
                        || v == json!({"mcp":{"servers":{}}})
                        || v == json!({"mcp":{}})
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
        }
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
            matches!(
                key.as_str(),
                "codex-active.mcp" | "codex-active.instructions"
            ) && targets.get(key).is_none_or(|t| t.path != r.path)
        });
        if inactive {
            clients.retain(|(_, n, _)| n != "codex-active");
            targets.retain(|k, _| !k.starts_with("codex-active."));
        }
        for (key, r) in &manifest.entries {
            if inactive
                && matches!(
                    key.as_str(),
                    "codex-active.mcp" | "codex-active.instructions"
                )
            {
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
        };
        if let Some(rec) = old {
            if actual.is_some() {
                record.created = rec.created;
                record.newline = rec.newline;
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
        if before != after {
            self.changes.push(Change {
                path: target.path.clone(),
                before,
                after,
            })
        }
        Ok(())
    }
    fn finish(mut self, apply: bool, json: bool) -> io::Result<i32> {
        if self.notes.is_empty() {
            self.notes.push("No changes".into())
        }
        let after = if self.manifest.entries.is_empty() {
            Node::Missing
        } else {
            Node::File(serde_json::to_vec_pretty(&self.manifest)?)
        };
        if self.state != after {
            self.changes.push(Change {
                path: self.home.join(STATE),
                before: self.state,
                after,
            })
        }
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
                if matches!(t.kind, Kind::Mcp(_) | Kind::Link(_))
                    && t.render(&Node::Missing, &self.exe, r, true)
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
            list.push(format!(
                "{name} · {} · MCP {} · instructions {}{}",
                if *detected { "detected" } else { "absent" },
                self.status(&format!("{name}.mcp")),
                self.status(&format!("{name}.instructions")),
                if self.targets.contains_key(&link) {
                    format!(" · link {}", self.status(&link))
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
    fn select(
        &mut self,
        names: &[String],
        instructions: bool,
        enable: bool,
        adopt: bool,
        host: Option<&str>,
    ) -> io::Result<()> {
        let resolved = if enable && !instructions && !names.is_empty() {
            Some(host_id(host)?)
        } else {
            None
        };
        for name in names {
            if instructions {
                self.change(&format!("{name}.instructions"), enable, false, None)?;
                continue;
            }
            self.change(&format!("{name}.mcp"), enable, adopt, resolved.as_deref())?;
            let link = format!("{name}.link");
            if self.targets.contains_key(&link) {
                self.change(&link, enable, adopt, None)?;
            }
        }
        if !instructions && !names.is_empty() {
            let needed = self.manifest.entries.keys().any(|k| k.ends_with(".mcp"));
            if enable || !needed {
                self.change("shared.skill", needed, adopt, None)?;
            }
        }
        Ok(())
    }
    fn shim_plan(&mut self, profile: Option<Profile>, shell: Option<&str>) -> io::Result<()> {
        for tool in shims::MANAGED {
            let enable = match profile {
                Some(Profile::Standard) => shims::STANDARD.contains(tool),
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
    if selection.client == Client::Agy && selection.instructions {
        return Err(io::Error::other(
            "agy uses the shared skill, no instruction file",
        ));
    }
    let names = plan
        .clients
        .iter()
        .filter(|(c, _, _)| {
            selection.client == *c
                || (selection.client == Client::All
                    && (*c != Client::Agy || (!enable && !selection.instructions)))
        })
        .map(|(_, n, _)| n.clone())
        .collect::<Vec<_>>();
    plan.select(
        &names,
        selection.instructions,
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
            .map(|(_, n, d)| (n.clone(), *d))
            .collect::<Vec<_>>();
        let Some(opts) = crate::menu::choose(&clients, offline, shell)? else {
            return Ok(0);
        };
        names = opts.clients;
        instructions = opts.instructions;
        adopt |= opts.adopt;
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
                .filter(|(c, _, d)| *d && *c != Client::Agy)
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
    plan.select(&names, false, true, adopt, host.as_deref())?;
    plan.select(&instructions, true, true, false, None)?;
    let apply = options.yes
        || if interactive && !plan.notes.is_empty() {
            eprintln!("Review these changes\n{}", plan.notes.join("\n"));
            ask("Apply all selected changes?")?
        } else {
            false
        };
    plan.finish(apply && !options.dry_run, json)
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
