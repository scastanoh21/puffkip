//! Local presentation only. Never copy labels into a Job or a wire reply.
use super::{Job, Phase, Span};
use crate::{
    aliases, database as db,
    origin::{self, Origin},
};
use clap::ValueEnum;
use std::{collections::BTreeMap, io};

type CacheKey = (String, Vec<(u64, String, Phase)>);

#[derive(Default, Clone, Copy)]
struct Times {
    queued: Option<u64>,
    started: Option<u64>,
    ended: Option<u64>,
}

fn duration(ms: u64) -> String {
    let seconds = ms / 1000;
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    match h {
        0 => format!("{m:02}:{s:02}"),
        1..=999 => format!("{h}:{m:02}:{s:02}"),
        _ => format!("{}d", h / 24),
    }
}
impl Times {
    fn elapsed(self, phase: &Phase, now: u64) -> Option<String> {
        if self.ended.is_some() {
            return None;
        }
        let from = match phase {
            Phase::Running => self.started?,
            Phase::Queued if self.started.is_none() => self.queued?,
            _ => return None,
        };
        now.checked_sub(from).map(duration)
    }
}

#[derive(Default)]
pub(super) struct Labels {
    key: CacheKey,
    times: BTreeMap<u64, Times>,
    rows: BTreeMap<u64, Row>,
    names: BTreeMap<String, String>,
}

pub(super) struct Row {
    pub source: String,
    pub work: String,
    pub session: String,
    pub project: String,
    pub worktree: String,
    pub branch: String,
}

impl Labels {
    pub fn elapsed(&self, job: &Job) -> Option<String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis();
        self.times
            .get(&job.ticket)?
            .elapsed(&job.phase, now.try_into().ok()?)
    }

    pub fn waited(&self, job: &Job) -> Option<String> {
        let t = self.times.get(&job.ticket)?;
        Some(duration(t.started?.checked_sub(t.queued?)?))
    }

    pub fn visible(&self) -> bool {
        !self.rows.is_empty()
    }
    pub fn get(&self, ticket: u64) -> Option<&Row> {
        self.rows.get(&ticket)
    }

    pub fn refresh(&mut self, host: &str, jobs: &[Job]) {
        if jobs.is_empty() {
            *self = Self::default();
            return;
        }
        let names = crate::runtime::existing_directory()
            .ok()
            .map(|d| crate::checkout_names::labels(&d))
            .unwrap_or_default();
        // Origin and work class are immutable. Re-read only on a new set of
        // visible tickets, a phase change or a local name change, never for animation frames.
        let key = (
            host.to_owned(),
            jobs.iter()
                .map(|j| (j.ticket, j.id.clone(), j.phase.clone()))
                .collect(),
        );
        if self.key == key && self.names == names {
            return;
        }
        let mut times = BTreeMap::new();
        *self = match load(host, jobs, &names, &mut times) {
            Ok(rows) => Self {
                key,
                rows,
                names,
                times,
            },
            Err(_) => Self::default(),
        }
    }
}

fn load(
    host: &str,
    jobs: &[Job],
    names: &BTreeMap<String, String>,
    times: &mut BTreeMap<u64, Times>,
) -> io::Result<BTreeMap<u64, Row>> {
    let mut c = db::reader()?;
    let tx = c.transaction().map_err(db::err)?;
    let local: String = tx
        .query_row("SELECT value FROM meta WHERE key='host'", [], |r| r.get(0))
        .map_err(db::err)?;
    if local != host {
        return Err(io::Error::other("host mismatch"));
    }
    let mut query = tx.prepare("SELECT attribution,work,queued_ms,started_ms,ended_ms FROM jobs LEFT JOIN timeline USING(ticket) WHERE ticket=? AND json_extract(data,'$.id')=?")
        .or_else(|_| {
            tx.prepare(
                "SELECT attribution,work FROM jobs WHERE ticket=? AND json_extract(data,'$.id')=?",
            )
        })
        .map_err(db::err)?;
    let mut records = Vec::new();
    for job in jobs {
        let (raw, work): (Option<String>, Option<String>) = query
            .query_row(rusqlite::params![job.ticket, job.id], |r| {
                times.insert(
                    job.ticket,
                    Times {
                        queued: r.get(2).ok(),
                        started: r.get(3).ok(),
                        ended: r.get(4).ok(),
                    },
                );
                Ok((r.get(0)?, r.get(1)?))
            })
            .map_err(db::err)?;
        let Some(o) = raw
            .and_then(|s| serde_json::from_str::<crate::integration::Attribution>(&s).ok())
            .filter(|a| a.valid())
            .and_then(|a| a.origin)
        else {
            continue;
        };
        let work = work
            .filter(|s| crate::learning::Work::from_str(s, false).is_ok())
            .unwrap_or_default();
        records.push((job.ticket, o, work));
    }
    drop(query);
    tx.commit().map_err(db::err)?;
    let peers: Vec<_> = records
        .iter()
        .flat_map(|(_, o, _)| o.identifiers())
        .map(|(_, f)| f.text())
        .filter(|s| origin::valid_id(s))
        .collect();
    let label = |kind, id: &str| {
        if !origin::valid_id(id) {
            return id.to_owned();
        }
        names
            .get(&format!("{kind}-{id}"))
            .cloned()
            .unwrap_or_else(|| aliases::short(kind, id, &peers))
    };
    Ok(records
        .iter()
        .map(|(ticket, o, work)| {
            (
                *ticket,
                Row {
                    source: source(o),
                    work: work.clone(),
                    worktree: label('W', o.worktree.text()),
                    project: label('P', o.project.text()),
                    branch: label('B', o.branch.text()),
                    session: label('S', o.session.text()),
                },
            )
        })
        .collect())
}

fn source(o: &Origin) -> String {
    format!(
        "{} → {}",
        origin::agent_name(o.agent.text()),
        o.launcher.text()
    )
}

impl Row {
    pub fn summary(&self, width: usize, fallback: &str) -> String {
        let source = self
            .source
            .replace("Claude Code", "Claude")
            .replace("Herdr Core", "Herdr");
        let context = [&self.worktree, &self.project, &self.session]
            .into_iter()
            .find(|s| s.as_str() != "unknown");
        let mut text = match source.as_str() {
            "unknown → unknown" => String::new(),
            _ => source.replace("unknown", "?"),
        };
        if let Some(name) = context {
            if !text.is_empty() {
                if Span::raw(format!("{text} · {name}")).width() > width
                    && let Some((agent, launcher)) = text.split_once(" → ")
                {
                    let primary = if agent == "?" { launcher } else { agent };
                    return format!("{primary} · {name}");
                }
                text.push_str(" · ");
            }
            text.push_str(name);
        }
        let work = if self.work.is_empty() {
            fallback
        } else {
            &self.work
        };
        if text.is_empty() {
            return work.to_owned();
        }
        let full = format!("{text} · {work}");
        if Span::raw(&full).width() <= width {
            full
        } else {
            text
        }
    }
}

// Use terminal cells for CJK and combining characters. Never split UTF-8.
pub(super) fn column(text: &str, width: usize) -> String {
    let clipped = Span::raw(text).width() > width;
    let budget = width.saturating_sub(usize::from(clipped));
    let mut out = String::new();
    for ch in text.chars() {
        out.push(ch);
        if Span::raw(&out).width() > budget {
            out.pop();
            break;
        }
    }
    if clipped && width > 0 {
        out.push('…');
    }
    out.push_str(&" ".repeat(width.saturating_sub(Span::raw(&out).width())));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_local_context_when_compact_and_respects_cell_widths() {
        let row = Row {
            source: "Claude Code → Orca".into(),
            work: "vite".into(),
            worktree: "MintTree".into(),
            project: "unknown".into(),
            session: "unknown".into(),
            branch: "unknown".into(),
        };
        assert_eq!(row.summary(40, "id"), "Claude → Orca · MintTree · vite");
        assert_eq!(row.summary(17, "id"), "Claude · MintTree");
        for width in 0..20 {
            assert_eq!(Span::raw(column("東京 / app", width)).width(), width);
        }
    }
}

#[cfg(test)]
mod clock_tests {
    use super::*;
    #[test]
    fn elapsed_uses_phase_and_never_guesses_start() {
        let mut t = Times {
            queued: Some(1000),
            ..Times::default()
        };
        assert_eq!(t.elapsed(&Phase::Queued, 66000).as_deref(), Some("01:05"));
        assert_eq!(t.elapsed(&Phase::Running, 66000), None);
        t.started = Some(66000);
        assert_eq!(t.elapsed(&Phase::Queued, 67000), None);
        assert_eq!(t.elapsed(&Phase::Running, 67000).as_deref(), Some("00:01"));
        assert_eq!(
            t.elapsed(&Phase::Running, 3667000).as_deref(),
            Some("1:00:01")
        );
        assert_eq!(t.elapsed(&Phase::Running, 65000), None);
        assert_eq!(t.elapsed(&Phase::Uncertain, 67000), None);
        t.ended = Some(68000);
        assert_eq!(t.elapsed(&Phase::Running, 69000), None);
    }
}
