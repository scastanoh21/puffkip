//! Local control plane. These requests are never part of MCP's Query enum.
use crate::{
    adaptive::Config,
    learning::Setting,
    prevention::Mode,
    protocol::{Reply, Request, Response},
};
use serde::{Deserialize, Serialize};
use std::io;

#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Values {
    pub policy: Config,
    pub learning: Setting,
    pub prevention: Mode,
}
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub host: String,
    pub revision: String,
    pub margin_bytes: u64,
    pub active: usize,
    pub draining: bool,
    pub values: Values,
}
#[derive(Debug, Serialize, Deserialize)]
pub enum Command {
    Get,
    Apply {
        host: String,
        revision: String,
        values: Values,
        policy: PolicyWrite,
    },
    Reload {
        host: String,
        revision: String,
    },
}
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum PolicyWrite {
    IfChanged,
    Persist,
    Reset,
}

impl Snapshot {
    pub(crate) fn apply(&self, values: Values, policy: PolicyWrite) -> Command {
        Command::Apply {
            host: self.host.clone(),
            revision: self.revision.clone(),
            values,
            policy,
        }
    }
    pub(crate) fn decode(response: Response, expected: Option<&str>) -> io::Result<Self> {
        if expected.is_some_and(|h| h != response.host) {
            return Err(io::Error::other("daemon host changed"));
        }
        match response.result {
            Reply::Read(v) => {
                let s: Self = serde_json::from_value(v)?;
                if s.host.is_empty() || s.host != response.host || s.revision.is_empty() {
                    return Err(io::Error::other("invalid settings identity"));
                }
                s.values.policy.validate()?;
                Ok(s)
            }
            Reply::Error(e) => Err(io::Error::other(e)),
            _ => Err(io::Error::other("unsupported settings response")),
        }
    }
}

pub(crate) fn request(cmd: Command) -> io::Result<Snapshot> {
    let expected = match &cmd {
        Command::Apply { host, .. } | Command::Reload { host, .. } => Some(host.clone()),
        Command::Get => None,
    };
    let response = crate::protocol::local(&Request::Settings(cmd)).map_err(lost)?;
    Snapshot::decode(response, expected.as_deref())
}

/// A settings write may have been applied even when its reply was lost, so
/// failures after the request left say so. Offline and permission errors keep
/// their own text because nothing was sent.
fn lost(error: io::Error) -> io::Error {
    use io::ErrorKind::*;
    match error.kind() {
        UnexpectedEof | InvalidData | WouldBlock | TimedOut | ConnectionReset | BrokenPipe => {
            io::Error::new(
                error.kind(),
                "Settings unavailable or reply lost. Check the daemon version and re-read live policy.",
            )
        }
        _ => error,
    }
}
