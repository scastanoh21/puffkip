//! Submission-time evidence, never authority. Only typed fields cross IPC.
use crate::{
    database as db,
    integration::{Attribution, Source},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io;

pub(crate) fn digest(salt: &[u8; 32], kind: &str, input: &[u8]) -> String {
    let mut d = Sha256::new();
    d.update(b"puffkip.origin.v1\0");
    d.update(salt);
    d.update(kind);
    d.update([0]);
    d.update(input);
    format!("{:x}", d.finalize())
}
pub(crate) fn valid_id(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    #[default]
    Unknown,
    Conflict,
    Declared,
    Inferred,
    Launcher,
    Herdr,
    Orca,
    Git,
    Directory,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    #[default]
    Unknown,
    Low,
    Medium,
    High,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Field {
    pub value: Option<String>,
    pub source: Evidence,
    pub confidence: Confidence,
}
impl Field {
    fn new(value: Option<String>, source: Evidence) -> Self {
        use Evidence::*;
        if value.is_none() && source != Conflict {
            return Self::default();
        }
        let confidence = match source {
            Conflict | Unknown => Confidence::Unknown,
            Inferred | Directory => Confidence::Low,
            Declared | Launcher => Confidence::Medium,
            Herdr | Orca | Git => Confidence::High,
        };
        Self {
            value,
            source,
            confidence,
        }
    }
    fn label(value: &str, source: Evidence) -> Self {
        Self::new(Some(value.into()), source)
    }
    fn conflict() -> Self {
        Self::new(None, Evidence::Conflict)
    }
    pub fn text(&self) -> &str {
        self.value
            .as_deref()
            .unwrap_or(if self.source == Evidence::Conflict {
                "conflict"
            } else {
                "unknown"
            })
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub version: u8,
    pub agent: Field,
    pub launcher: Field,
    pub session: Field,
    pub terminal: Field,
    pub parent: Field,
    pub project: Field,
    pub worktree: Field,
    pub branch: Field,
}
/// One agent CLI that Puffkip recognizes by name.
pub struct Agent {
    /// Executable basename, also the stored category.
    pub name: &'static str,
    /// Human label for interactive views.
    pub label: &'static str,
    /// Environment variable the agent exports for its own session, if known.
    pub session_env: Option<&'static str>,
}

/// The single catalog of known agents. Launch validation, process
/// observation, grouped views and the MCP schema all read this table.
pub const CATALOG: [Agent; 6] = [
    Agent {
        name: "claude",
        label: "Claude Code",
        session_env: Some("CLAUDE_CODE_SESSION_ID"),
    },
    Agent {
        name: "codex",
        label: "Codex",
        session_env: Some("CODEX_THREAD_ID"),
    },
    Agent {
        name: "opencode",
        label: "OpenCode",
        session_env: Some("OPENCODE_SESSION_ID"),
    },
    Agent {
        name: "pi",
        label: "Pi",
        session_env: Some("PI_SESSION_ID"),
    },
    Agent {
        name: "agy",
        label: "Antigravity",
        session_env: Some("AGY_SESSION_ID"),
    },
    Agent {
        name: "omp",
        label: "Oh My Pi",
        session_env: None,
    },
];

/// Names of the known agents, in catalog order.
pub const AGENTS: [&str; CATALOG.len()] = {
    let mut names = [""; CATALOG.len()];
    let mut index = 0;
    while index < CATALOG.len() {
        names[index] = CATALOG[index].name;
        index += 1;
    }
    names
};

/// Longest accepted agent name in bytes.
pub const MAX_AGENT_NAME: usize = 32;

/// The catalog name equal to `name`, if it is a known agent.
pub fn known_agent(name: &str) -> Option<&'static str> {
    AGENTS.iter().copied().find(|agent| *agent == name)
}

/// Whether `name` is acceptable as an agent category. The catalog is open:
/// any plain executable basename passes, so unknown agents launch and group
/// under their own name. Separators, control characters, leading dots or
/// dashes and the reserved evidence words are refused.
pub fn safe_agent(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_AGENT_NAME
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !matches!(name, "unknown" | "conflict")
}

pub(crate) fn agent_name(agent: &str) -> &str {
    CATALOG
        .iter()
        .find(|known| known.name == agent)
        .map_or(agent, |known| known.label)
}
impl Origin {
    pub fn valid(&self) -> bool {
        self.version == 1
            && self.agent.value.as_ref().is_none_or(|s| safe_agent(s))
            && self
                .launcher
                .value
                .as_ref()
                .is_none_or(|s| matches!(s.as_str(), "Herdr Core" | "Herdr TUI" | "Orca" | "Shell"))
            && self.identifiers().iter().all(|(k, f)| {
                f.value
                    .as_ref()
                    .is_none_or(|s| valid_id(s) || (*k == 'B' && s == "detached"))
            })
            && self
                .identifiers()
                .iter()
                .map(|(_, f)| *f)
                .chain([&self.agent, &self.launcher])
                .all(|f| {
                    *f == Field::new(f.value.clone(), f.source)
                        && !(f.value.is_some()
                            && matches!(f.source, Evidence::Unknown | Evidence::Conflict))
                })
    }
    pub fn identifiers(&self) -> [(char, &Field); 6] {
        [
            ('S', &self.session),
            ('T', &self.terminal),
            ('T', &self.parent),
            ('P', &self.project),
            ('W', &self.worktree),
            ('B', &self.branch),
        ]
    }
}

pub(crate) fn identify(salt: &[u8; 32], get: impl Fn(&str) -> Option<String>) -> (Field, Field) {
    use Evidence::*;
    let mut names = vec![];
    let mut sessions = vec![];
    let declared = CATALOG
        .iter()
        .filter_map(|agent| Some((agent.session_env?, agent.name)))
        .chain([("PUFFKIP_SESSION", "")]);
    for (var, name) in declared {
        if let Some(value) = get(var) {
            if !acceptable(&value) {
                return (Field::conflict(), Field::conflict());
            }
            sessions.push(value);
            if !name.is_empty() {
                names.push((name.to_owned(), Inferred))
            }
        }
    }
    for (var, source) in [
        ("PUFFKIP_AGENT", Declared),
        ("PUFFKIP_LAUNCHED_AGENT", Launcher),
    ] {
        if let Some(name) = get(var) {
            if !safe_agent(&name) {
                return (Field::conflict(), Field::conflict());
            }
            names.push((name, source));
        }
    }
    let agent = match names.last() {
        Some((name, _)) if names.iter().any(|(n, _)| n != name) => {
            return (Field::conflict(), Field::conflict());
        }
        Some((name, source)) => Field::label(name, *source),
        None => Field::default(),
    };
    if agent.source == Conflict {
        return (agent, Field::conflict());
    }
    let session = match sessions.first() {
        Some(v) if sessions.iter().any(|s| s != v) => Field::conflict(),
        Some(v) => Field::new(
            Some(digest(
                salt,
                &format!("session/{}", agent.text()),
                v.as_bytes(),
            )),
            Declared,
        ),
        None => match get("ORCA_AGENT_SESSION_ID") {
            Some(id) if acceptable(&id) => {
                Field::new(Some(digest(salt, "session/orca", id.as_bytes())), Declared)
            }
            Some(_) => Field::conflict(),
            None => Field::default(),
        },
    };
    (agent, session)
}
pub fn mine() -> io::Result<String> {
    let (_, session) = identify(&db::salt()?, read_env);
    session
        .value
        .ok_or_else(|| io::Error::other("Session unknown or conflicting. No matches."))
}
fn acceptable(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= 1024 && !id.chars().any(char::is_control)
}
fn read_env(k: &str) -> Option<String> {
    std::env::var_os(k).map(|s| s.into_string().unwrap_or_default())
}

/// Whether any client context variable is present. The check is a superset
/// of what `context` reads, so a false answer means no launcher can be found.
fn client_context(mut keys: impl Iterator<Item = std::ffi::OsString>) -> bool {
    keys.any(|key| {
        let key = key.as_encoded_bytes();
        key.starts_with(b"HC_") || key.starts_with(b"HERDR_") || key.starts_with(b"ORCA_")
    })
}

/// A context without a launcher is attributed to Git when the file-based
/// probe finds a repository, as the subprocess probe in `context` would.
fn git_fallback(a: &mut Attribution, repository: bool) -> bool {
    let upgrade = repository && a.source == Source::Shell;
    if upgrade {
        a.source = Source::Git;
    }
    upgrade
}

pub(crate) fn capture() -> Attribution {
    use Evidence::*;
    // New records keep only salted IDs from `origin_git`, which reads `.git`
    // directly. Detect the launcher alone so no submission spawns
    // `git rev-parse`, inside Herdr or Orca or not.
    let probed = client_context(std::env::vars_os().map(|(key, _)| key));
    let mut a = if probed {
        crate::context::detect_without_workspace()
    } else {
        Attribution {
            origin: None,
            source: Source::Shell,
            terminal: None,
            parent: None,
            workspace: None,
            degraded: true,
        }
    };
    let cwd = std::env::current_dir().ok();
    let Ok(salt) = db::salt() else {
        if a.source == Source::Shell {
            let repository = cwd
                .as_ref()
                .is_some_and(|p| crate::origin_git::detect(p, &[0; 32]).project.is_some());
            git_fallback(&mut a, repository);
        }
        a.degraded = true;
        a.terminal = None;
        a.parent = None;
        a.workspace = None;
        return a;
    };
    let git = cwd
        .as_ref()
        .map(|p| crate::origin_git::detect(p, &salt))
        .unwrap_or_default();
    if git_fallback(&mut a, git.project.is_some()) {
        a.degraded = false;
    }
    let (agent, session) = identify(&salt, read_env);
    let evidence = if a.degraded { Declared } else { Herdr };
    let orca_terminal = read_env("ORCA_TERMINAL_HANDLE").filter(|s| acceptable(s));
    let orca = orca_terminal.is_some()
        || ["ORCA_AGENT_SESSION_ID", "ORCA_STRUCTURED_SESSION"]
            .iter()
            .any(|k| read_env(k).is_some_and(|s| acceptable(&s) && s != "0" && s != "false"));
    let launcher = match a.source {
        Source::HerdrCore => Field::label("Herdr Core", evidence),
        Source::HerdrTui => Field::label("Herdr TUI", evidence),
        Source::Orca => Field::label("Orca", Orca),
        Source::Shell | Source::Git if orca => Field::label("Orca", Declared),
        Source::Shell | Source::Git => Field::default(),
    };
    let project = if git.project.is_some() {
        Field::new(git.project, Git)
    } else {
        Field::new(
            cwd.and_then(|p| crate::project::digest(&p, &salt).ok())
                .map(db::hex),
            Directory,
        )
    };
    let handle = |v: &Option<String>, kind: &str| {
        Field::new(
            v.as_ref().map(|s| digest(&salt, kind, s.as_bytes())),
            evidence,
        )
    };
    let terminal = if launcher.text() == "Orca" {
        Field::new(
            orca_terminal.map(|v| digest(&salt, "terminal/orca", v.as_bytes())),
            Declared,
        )
    } else {
        handle(&a.terminal, "terminal")
    };
    let parent = handle(&a.parent, "parent");
    let worktree = Field::new(git.worktree, Git);
    let branch = if git.detached {
        Field::label("detached", Git)
    } else {
        Field::new(git.branch, Git)
    };
    // New records have only salted IDs. Preserve the old source and degraded bit.
    a.terminal = None;
    a.parent = None;
    a.workspace = None;
    a.origin = Some(Box::new(Origin {
        version: 1,
        agent,
        launcher,
        session,
        terminal,
        parent,
        project,
        worktree,
        branch,
    }));
    a
}

// Additive, transactional extension of schema 1. Old attribution blobs stay byte-identical.
pub(crate) fn migrate(c: &rusqlite::Connection) -> io::Result<()> {
    use rusqlite::OptionalExtension;
    let tx = c.unchecked_transaction().map_err(db::err)?;
    let version: Option<String> = tx
        .query_row(
            "SELECT value FROM meta WHERE key='origin.version'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(db::err)?;
    match version.as_deref() {
        Some("1") => return Ok(()),
        Some(_) => return Err(io::Error::other("unsupported origin schema")),
        None => {}
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS jobs_attributed ON jobs(ticket) WHERE attribution IS NOT NULL;
 INSERT INTO meta(key,value) VALUES('origin.version','1');",
    )
    .map_err(db::err)?;
    tx.commit().map_err(db::err)
}

pub(crate) fn retained(
    c: &rusqlite::Connection,
) -> io::Result<std::collections::BTreeMap<u64, Box<Origin>>> {
    let mut stmt=c.prepare("SELECT ticket,attribution FROM jobs WHERE attribution IS NOT NULL ORDER BY ticket DESC LIMIT 4352").map_err(db::err)?;
    let mut out = std::collections::BTreeMap::new();
    for row in stmt
        .query_map([], |r| Ok((r.get::<_, u64>(0)?, r.get::<_, String>(1)?)))
        .map_err(db::err)?
    {
        let (t, s) = row.map_err(db::err)?;
        let a: Attribution =
            serde_json::from_str(&s).map_err(|_| io::Error::other("invalid stored evidence"))?;
        if !a.valid() {
            return Err(io::Error::other("invalid origin"));
        }
        if let Some(o) = a.origin {
            out.insert(t, o);
        }
    }
    Ok(out)
}

#[derive(clap::Args)]
pub struct Alias {
    /// A retained local ticket with submission evidence.
    ticket: u64,
    #[arg(value_parser = ["session","terminal","project","worktree","branch"])]
    field: String,
    /// Private name of up to 16 terminal cells.
    #[arg(required_unless_present = "remove", conflicts_with = "remove")]
    label: Option<String>,
    /// Forget the local name and show the opaque identifier again.
    #[arg(long)]
    remove: bool,
    /// Save this change in the local queue directory.
    #[arg(long)]
    yes: bool,
}

impl Alias {
    pub fn execute(self, json: bool) -> io::Result<i32> {
        let dir = crate::runtime::existing_directory()?;
        let c = db::open(&dir, false)?;
        let a = submitted(&c, self.ticket)?;
        let o = a
            .and_then(|a| a.origin)
            .ok_or_else(|| io::Error::other("no submission evidence for this ticket"))?;
        let (kind, field) = match self.field.as_str() {
            "session" => ('S', o.session),
            "terminal" => ('T', o.terminal),
            "worktree" => ('W', o.worktree),
            "project" => ('P', o.project),
            "branch" => ('B', o.branch),
            _ => return Err(io::Error::other("unknown field")),
        };
        let id = field.text();
        if !valid_id(id) {
            return Err(io::Error::other("no reliable identifier for this field"));
        }
        let changed = crate::aliases::edit(&dir, kind, id, self.label.as_deref(), self.yes)?;
        let action = if self.remove { "remove" } else { "set" };
        let status = if !changed {
            "unchanged"
        } else if self.yes {
            "saved"
        } else {
            "preview"
        };
        if json {
            println!(
                "{}",
                serde_json::json!({"ticket":self.ticket,"field":self.field,"action":action,"status":status})
            );
        } else {
            println!(
                "{status} · {action} local {} name for ticket #{} and all matching tickets{}",
                self.field,
                self.ticket,
                self.label
                    .as_ref()
                    .map(|name| format!(" → {name}"))
                    .unwrap_or_default()
            );
            if changed && !self.yes {
                println!("Repeat with --yes to apply.");
            }
        }
        Ok(0)
    }
}

fn submitted(c: &rusqlite::Connection, t: u64) -> io::Result<Option<Attribution>> {
    let raw: Option<String> = c
        .query_row("SELECT attribution FROM jobs WHERE ticket=?", [t], |r| {
            r.get(0)
        })
        .map_err(|_| io::Error::other("ticket unavailable"))?;
    let a = raw
        .map(|s| serde_json::from_str::<Attribution>(&s))
        .transpose()
        .map_err(|_| io::Error::other("invalid stored evidence"))?;
    if a.as_ref().is_some_and(|v| !v.valid()) {
        return Err(io::Error::other("invalid origin"));
    }
    Ok(a)
}

pub fn execute(ticket: Option<u64>, json: bool) -> io::Result<i32> {
    let dir = crate::runtime::existing_directory()?;
    let c = db::reader()?;
    let host: String = c
        .query_row("SELECT value FROM meta WHERE key='host'", [], |r| r.get(0))
        .map_err(db::err)?;
    let a = if let Some(t) = ticket {
        submitted(&c, t)?
    } else {
        Some(capture())
    };
    if a.as_ref().is_some_and(|v| !v.valid()) {
        return Err(io::Error::other("invalid origin"));
    }
    let o = a.as_ref().and_then(|v| v.origin.as_deref());
    if json {
        println!(
            "{}",
            serde_json::json!({"host":host,"ticket":ticket,"origin":o,"source":a.as_ref().map(|v|v.source),"degraded":a.as_ref().map(|v|v.degraded)})
        )
    } else if let Some(o) = o {
        let catalog = retained(&c)?;
        let peers: Vec<_> = catalog
            .values()
            .flat_map(|o| o.identifiers())
            .map(|(_, f)| f.text())
            .filter(|s| valid_id(s))
            .collect();
        println!("{} → {}", o.agent.text(), o.launcher.text());
        for ((kind, f), label) in o.identifiers().into_iter().zip([
            "Session", "Terminal", "Parent", "Project", "Worktree", "Branch",
        ]) {
            let id = f.text();
            let name = if valid_id(id) {
                crate::aliases::nickname(&dir, kind, id)
                    .or_else(|| {
                        if kind == 'W' {
                            crate::checkout_names::labels(&dir).remove(&format!("W-{id}"))
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| crate::aliases::short(kind, id, &peers))
            } else {
                id.into()
            };
            println!("{label}  {name}  · {:?} / {:?}", f.source, f.confidence);
        }
    } else {
        println!("Unknown origin · no submission evidence")
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sessions() {
        let s = |salt, agent: &str, id: &str| {
            identify(&[salt; 32], |k| match k {
                "PUFFKIP_AGENT" => Some(agent.into()),
                "PUFFKIP_SESSION" => Some(id.into()),
                _ => None,
            })
            .1
        };
        assert_ne!(s(1, "claude", "a"), s(1, "claude", "b"));
        assert_ne!(s(1, "claude", "a"), s(1, "codex", "a"));
        assert_ne!(s(1, "claude", "a"), s(2, "claude", "a"));
        assert_eq!(identify(&[0; 32], |_| None).1, Field::default());
        assert_eq!(identify(&[0; 32], |k| Some(k.into())).1, Field::conflict());
    }

    #[test]
    fn git_evidence_upgrades_only_a_context_without_launcher() {
        let context = |source| Attribution {
            origin: None,
            source,
            terminal: None,
            parent: None,
            workspace: None,
            degraded: source == Source::Shell,
        };
        let mut shell = context(Source::Shell);
        assert!(git_fallback(&mut shell, true));
        assert_eq!(shell.source, Source::Git);
        let mut outside = context(Source::Shell);
        assert!(!git_fallback(&mut outside, false));
        assert_eq!(outside.source, Source::Shell);
        for source in [Source::HerdrCore, Source::HerdrTui, Source::Orca] {
            let mut launched = context(source);
            assert!(!git_fallback(&mut launched, true));
            assert_eq!(launched.source, source);
        }
    }

    #[test]
    fn catalog_is_the_single_agent_table_and_includes_omp() {
        assert_eq!(AGENTS, ["claude", "codex", "opencode", "pi", "agy", "omp"]);
        for agent in &CATALOG {
            assert!(safe_agent(agent.name), "{}", agent.name);
            assert_eq!(known_agent(agent.name), Some(agent.name));
            assert_eq!(agent_name(agent.name), agent.label);
            assert_ne!(agent.label, agent.name);
        }
        assert_eq!(agent_name("omp"), "Oh My Pi");
        assert_eq!(known_agent("aider"), None);
        assert_eq!(agent_name("aider"), "aider");
    }

    #[test]
    fn open_agent_names_are_accepted_only_when_safe() {
        for name in ["omp", "aider", "goose-cli", "my_agent.v2", "Agent9"] {
            assert!(safe_agent(name), "{name}");
        }
        let long = "a".repeat(MAX_AGENT_NAME + 1);
        for name in [
            "",
            "unknown",
            "conflict",
            ".",
            "..",
            ".hidden",
            "-flag",
            "a/b",
            "../a",
            "a b",
            "a\nb",
            "a\0b",
            "agént",
            long.as_str(),
        ] {
            assert!(!safe_agent(name), "{name:?}");
        }
        let launched = |name: &'static str| {
            identify(&[7; 32], move |k| {
                (k == "PUFFKIP_LAUNCHED_AGENT").then(|| name.to_owned())
            })
            .0
        };
        assert_eq!(launched("omp"), Field::label("omp", Evidence::Launcher));
        assert_eq!(launched("aider"), Field::label("aider", Evidence::Launcher));
        assert_eq!(launched("../aider"), Field::conflict());
        let origin = |name: &str| Origin {
            version: 1,
            agent: Field::label(name, Evidence::Launcher),
            ..Origin::default()
        };
        assert!(origin("omp").valid());
        assert!(origin("aider").valid());
        assert!(!origin("a/b").valid());
        assert!(!origin("unknown").valid());
    }

    #[test]
    fn only_client_context_variables_trigger_context_detection() {
        let keys = |names: &[&str]| {
            names
                .iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>()
                .into_iter()
        };
        assert!(!client_context(keys(&["PATH", "HOME", "PUFFKIP_AGENT"])));
        assert!(!client_context(keys(&[])));
        for key in ["HC_TERMINAL_ID", "HERDR_ENV", "ORCA_TERMINAL_HANDLE"] {
            assert!(client_context(keys(&["PATH", key])), "{key}");
        }
    }
}
