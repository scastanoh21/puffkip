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
pub(crate) fn agent_name(agent: &str) -> &str {
    match agent {
        "claude" => "Claude Code",
        "codex" => "Codex",
        "opencode" => "OpenCode",
        "agy" => "Antigravity",
        "pi" => "Pi",
        v => v,
    }
}
const AGENTS: [&str; 5] = ["claude", "codex", "opencode", "pi", "agy"];
impl Origin {
    pub fn valid(&self) -> bool {
        self.version == 1
            && self
                .agent
                .value
                .as_ref()
                .is_none_or(|s| AGENTS.contains(&s.as_str()))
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

fn identify(salt: &[u8; 32], get: impl Fn(&str) -> Option<String>) -> (Field, Field) {
    use Evidence::*;
    let mut names = vec![];
    let mut sessions = vec![];
    for (var, name) in [
        ("CLAUDE_CODE_SESSION_ID", "claude"),
        ("CODEX_THREAD_ID", "codex"),
        ("OPENCODE_SESSION_ID", "opencode"),
        ("PI_SESSION_ID", "pi"),
        ("AGY_SESSION_ID", "agy"),
        ("PUFFKIP_SESSION", ""),
    ] {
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
            if !AGENTS.contains(&name.as_str()) {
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

pub(crate) fn capture() -> Attribution {
    use Evidence::*;
    let mut a = crate::context::detect();
    let Ok(salt) = db::salt() else {
        a.degraded = true;
        a.terminal = None;
        a.parent = None;
        a.workspace = None;
        return a;
    };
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
    let cwd = std::env::current_dir().ok();
    let git = cwd
        .as_ref()
        .map(|p| crate::origin_git::detect(p, &salt))
        .unwrap_or_default();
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
}
