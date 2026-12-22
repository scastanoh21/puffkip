use super::{Phase, Queue};
use crate::{
    adaptive::{Config, encode_config},
    changes::{self, Change, Node},
    learning::Setting,
    prevention::Mode,
    settings::{Command, PolicyWrite, Snapshot, Values},
};
use sha2::{Digest, Sha256};
use std::io;

impl Queue {
    fn snapshot(&self, files: &[Node; 2]) -> Snapshot {
        let values = Values {
            policy: self.config.clone(),
            learning: self.book.mode(),
            prevention: self.protection.mode,
        };
        let mut hash = Sha256::new();
        hash.update(&self.epoch);
        hash.update(self.generation.to_le_bytes());
        for file in files {
            if let Node::File(bytes) = file {
                hash.update([1]);
                hash.update(bytes.len().to_le_bytes());
                hash.update(bytes);
            } else {
                hash.update([0]);
            }
        }
        Snapshot {
            host: self.state.host.clone(),
            revision: format!("{:x}", hash.finalize()),
            margin_bytes: self.margin,
            active: self
                .state
                .jobs
                .iter()
                .filter(|j| matches!(j.phase, Phase::Running | Phase::Uncertain))
                .count(),
            draining: self.state.draining,
            values,
        }
    }
    pub(super) fn settings(&mut self, cmd: Command) -> io::Result<Snapshot> {
        let paths = [
            self.protection.path.with_file_name("policy.json"),
            self.protection.path.clone(),
        ];
        let read = |i: usize| match changes::read(&paths[i])? {
            Node::Link(_) => Err(io::Error::other("refusing linked settings file")),
            n => Ok(n),
        };
        let files = [read(0)?, read(1)?];
        let current = self.snapshot(&files);
        let (host, revision) = match &cmd {
            Command::Get => return Ok(current),
            Command::Reload { host, revision } | Command::Apply { host, revision, .. } => {
                (host, revision)
            }
        };
        if host != &current.host || revision != &current.revision {
            return Err(io::Error::other(
                "Settings changed. Press r to reload before editing.",
            ));
        }
        let _guard = self
            .state
            .admission_guard()
            .map_err(|_| io::Error::other("maintenance in progress"))?;
        let mut after = files.clone();
        let values = match cmd {
            Command::Get => unreachable!(),
            Command::Reload { .. } => {
                let policy = match &files[0] {
                    Node::Missing => Config::default(),
                    Node::File(bytes) => serde_json::from_slice(bytes)?,
                    _ => unreachable!(),
                };
                Values {
                    policy,
                    ..current.values
                }
            }
            Command::Apply { values, policy, .. } => {
                if policy == PolicyWrite::Reset {
                    if values.policy != Config::default() {
                        return Err(io::Error::other("invalid policy reset"));
                    }
                    after[0] = Node::Missing;
                } else if policy == PolicyWrite::Persist || values.policy != self.config {
                    after[0] = Node::File(encode_config(&values.policy)?);
                }
                if values.prevention != self.protection.mode {
                    let disk = match &files[1] {
                        Node::Missing => Mode::Observe,
                        Node::File(bytes) => serde_json::from_slice(bytes)?,
                        _ => unreachable!(),
                    };
                    if disk != self.protection.mode {
                        return Err(io::Error::other(
                            "prevention file conflicts with running mode",
                        ));
                    }
                    after[1] = if values.prevention == Mode::Observe {
                        Node::Missing
                    } else {
                        Node::File(serde_json::to_vec(&values.prevention)?)
                    };
                }
                values
            }
        };
        values.policy.validate()?;
        // Never expose a new scheduler configuration before both storage layers succeed.
        let mut writes: Vec<_> = (0..2)
            .filter(|&i| files[i] != after[i])
            .map(|i| Change {
                path: paths[i].clone(),
                before: files[i].clone(),
                after: after[i].clone(),
            })
            .collect();
        changes::commit(&writes).map_err(|_| {
            io::Error::other("Could not save settings files. Check permissions and reload.")
        })?;
        let prior = self.book.mode();
        if values.learning != prior {
            if self
                .book
                .control(crate::learning::Command::Set {
                    mode: values.learning,
                    yes: true,
                })
                .is_err()
            {
                for w in &mut writes {
                    std::mem::swap(&mut w.before, &mut w.after);
                }
                changes::commit(&writes).map_err(|_| {
                    io::Error::other(
                        "Rollback incomplete. Inspect saved settings before restarting.",
                    )
                })?;
                return Err(io::Error::other(
                    "Learning write failed. Settings unchanged.",
                ));
            }
            if prior == Setting::Off || values.learning == Setting::Off {
                self.measurements.clear();
                self.ignore_before = self.state.jobs.len();
                self.observations.clear();
            }
        }
        self.protection.activate(values.prevention);
        let p = &values.policy;
        if self.config.adaptive != p.adaptive
            || self.config.cpu_high != p.cpu_high
            || self.config.cpu_low != p.cpu_low
        {
            self.cpu.reconfigure();
        }
        self.config = values.policy;
        self.generation += 1;
        self.record_epoch();
        Ok(self.snapshot(&after))
    }
    /// Results are only comparable while version and policy stay the same.
    pub(super) fn record_epoch(&self) {
        self.state.record_epoch(&serde_json::json!({
            "policy": self.config,
            "learning": self.book.mode(),
            "prevention": self.protection.mode,
        }));
    }
}
