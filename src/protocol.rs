//! Only metadata crosses the socket. The client owns the command.
//!
//! [`Request`] and [`Reply`] are the wire contract, encoded as JSON by
//! [`crate::ipc`] with variant names as tags. Additions stay backward
//! compatible: a new request reaches an older daemon as an error reply or a
//! closed connection, and typed views such as [`Hello`] and [`Health`] are
//! decoded from replies every daemon already sends, so exhaustive matches on
//! [`Reply`] elsewhere keep compiling. Every local caller talks to the daemon
//! through [`exchange`], which bounds one round trip with one total deadline.
use crate::policy::Decision;
use serde::{Deserialize, Serialize};
use std::{io, path::Path, time::Duration};

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Settings(crate::settings::Command),
    Prevention(crate::prevention::Command),
    Learning(crate::learning::Command),
    Estimate {
        profile: crate::calibration::Profile,
        mode: crate::calibration::Mode,
    },
    Read {
        host: String,
        query: crate::integration::Query,
    },
    Bind {
        id: String,
        ticket: u64,
        pid: u32,
        external: bool,
        scoped: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope_unit: Option<String>,
    },
    MainExit {
        #[serde(default)]
        observation: Option<crate::calibration::Observation>,
        id: String,
        ticket: u64,
        code: i32,
        oom: Option<bool>,
    },
    Recover {
        id: String,
        ticket: u64,
        verified_stopped: bool,
    },
    Submit {
        #[serde(default)]
        warn_duplicates: bool,
        #[serde(default)]
        key: Option<[u8; 32]>,
        #[serde(default)]
        hint: Option<crate::learning::Hint>,
        #[serde(default)]
        attribution: Option<crate::integration::Attribution>,
        id: String,
        bytes: u64,
    },
    Confirm {
        id: String,
        ticket: u64,
    },
    Finish {
        id: String,
        ticket: u64,
        code: i32,
    },
    GroupMetrics {
        after: u64,
    },
    ProcessRoots,
    Status,
    Doctor,
    Plan {
        #[serde(default)]
        key: Option<[u8; 32]>,
        #[serde(default)]
        hint: Option<crate::learning::Hint>,
        bytes: u64,
    },
    Why {
        id: String,
    },
    Cancel {
        id: String,
    },
    /// Change admission only when the pinned queue is still idle.
    Maintenance {
        host: String,
        expected: bool,
        draining: bool,
    },
    /// Replace the scheduler image in place, only from an activated managed link.
    Handoff {
        host: String,
        target: String,
    },
    Drain,
    Resume,
    /// Negotiate the typed contract. Send [`Hello::request`] and decode the
    /// answer with [`Hello::decode`]; daemons that predate it answer with an
    /// error or close the connection, which means protocol version 0.
    Hello {
        version: u32,
        #[serde(default)]
        capabilities: Vec<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Phase {
    Queued,
    Running,
    Uncertain,
    Cancelled,
    Rejected,
    Finished(i32),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    /// Added to live reply copies only, never persisted with the stored job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_of: Option<u64>,
    pub id: String,
    pub ticket: u64,
    pub bytes: u64,
    pub phase: Phase,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub host: String,
    pub result: Reply,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    ProcessRoots(Vec<crate::identity::Identity>),
    Read(serde_json::Value),
    Reuse {
        parent: Job,
    },
    Queued(Job),
    Offer(Job),
    Permit(Job),
    Job {
        job: Job,
        decision: Option<Decision>,
    },
    Status {
        draining: bool,
        jobs: Vec<Job>,
        total: usize,
    },
    Doctor {
        degraded: bool,
        diagnostics: Vec<String>,
        available: Option<u64>,
    },
    Plan(Decision),
    Ok,
    Error(String),
}

/// Version of the typed contract in this module. It is independent of the
/// frame version in [`crate::ipc`], which changes only with the framing.
pub const PROTOCOL_VERSION: u32 = 1;
/// The daemon answers [`Request::Hello`].
pub const CAP_HELLO: &str = "hello";
/// Doctor replies can be read as a typed [`Health`].
pub const CAP_HEALTH: &str = "health";
/// The daemon answers [`Request::ProcessRoots`]. Older daemons advertise it
/// as the doctor line `process_roots=v1`.
pub const CAP_PROCESS_ROOTS: &str = "process_roots";
/// Optional features this build understands. Names are stable wire values.
pub const CAPABILITIES: [&str; 3] = [CAP_HELLO, CAP_HEALTH, CAP_PROCESS_ROOTS];

/// Default bound for each direction of one local request/response exchange.
pub const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(3);

/// The answer to [`Request::Hello`].
///
/// [`Reply`] has no dedicated variant, so clients that match it exhaustively
/// keep compiling. A daemon answers with [`Hello::reply`], which wraps this
/// value under a `hello` key in [`Reply::Read`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    pub daemon_version: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl Hello {
    /// What this build advertises.
    pub fn current() -> Self {
        Self {
            version: PROTOCOL_VERSION,
            daemon_version: crate::brand::VERSION.to_owned(),
            capabilities: CAPABILITIES.iter().map(|c| (*c).to_owned()).collect(),
        }
    }

    /// The request a client sends to open negotiation.
    pub fn request() -> Request {
        let Self {
            version,
            capabilities,
            ..
        } = Self::current();
        Request::Hello {
            version,
            capabilities,
        }
    }

    /// The reply a daemon sends for [`Request::Hello`].
    pub fn reply(&self) -> Reply {
        Reply::Read(serde_json::json!({ "hello": self }))
    }

    /// Decode a reply to [`Hello::request`]. Any other reply, including the
    /// error a daemon without hello sends, is `None`.
    pub fn decode(reply: &Reply) -> Option<Self> {
        let Reply::Read(value) = reply else {
            return None;
        };
        let hello: Self = serde_json::from_value(value.get("hello")?.clone()).ok()?;
        (!hello.daemon_version.trim().is_empty()).then_some(hello)
    }

    /// What a daemon without hello reveals in its doctor diagnostics: its
    /// `daemon_version=` line and feature markers such as `process_roots=v1`.
    /// The version is 0 because no negotiation took place.
    pub fn from_doctor(diagnostics: &[String]) -> Self {
        let daemon_version = diagnostics
            .iter()
            .find_map(|d| d.strip_prefix("daemon_version="))
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("unknown")
            .to_owned();
        let mut capabilities = Vec::new();
        if diagnostics.iter().any(|d| d == "process_roots=v1") {
            capabilities.push(CAP_PROCESS_ROOTS.to_owned());
        }
        Self {
            version: 0,
            daemon_version,
            capabilities,
        }
    }

    pub fn supports(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|c| c == capability)
    }
}

/// Typed host health, read from a [`Reply::Doctor`].
///
/// `Reply::Doctor` keeps its `diagnostics: Vec<String>` for compatibility;
/// this view gives callers stable fields instead of prefix matching. Unknown
/// or missing values stay `None` rather than defaulting to zero.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub degraded: bool,
    /// Host CPU busy in basis points (`10_000` is 100%).
    #[serde(default)]
    pub cpu_bp: Option<u64>,
    /// Platform reason for the pressure gate, for example `calm` or
    /// `swap_floor_breached`. Platforms without one report `closed` or
    /// `calm` from the plain pressure state.
    #[serde(default)]
    pub pressure_reason: Option<String>,
    /// `adaptive` or `serial`.
    #[serde(default)]
    pub admission_mode: Option<String>,
    /// Running jobs. Read from an `active=` line when the daemon sends one,
    /// otherwise counted from per-job usage lines.
    #[serde(default)]
    pub active: Option<usize>,
    /// Jobs whose ownership is unresolved.
    #[serde(default)]
    pub uncertain: usize,
    #[serde(default)]
    pub available_bytes: Option<u64>,
    /// Memory protected from admission.
    #[serde(default)]
    pub margin_bytes: Option<u64>,
}

impl Health {
    /// Parse the fields of a doctor reply.
    pub fn parse(available: Option<u64>, degraded: bool, diagnostics: &[String]) -> Self {
        let value = |prefix: &str| diagnostics.iter().find_map(|d| d.strip_prefix(prefix));
        let pressure_reason = value("pressure_reason=")
            .or_else(|| match value("pressure=") {
                Some("closed") => Some("closed"),
                Some("open") => Some("calm"),
                _ => None,
            })
            .filter(|v| !v.is_empty() && *v != "unknown")
            .map(str::to_owned);
        let admission_mode = value("admission=")
            .and_then(|line| line.split_whitespace().next())
            .filter(|mode| matches!(*mode, "adaptive" | "serial"))
            .map(str::to_owned);
        // Usage lines exist for each running job (at most 32, above any
        // supported concurrency) on daemons that also report admission.
        let active = value("active=").and_then(|v| v.parse().ok()).or_else(|| {
            admission_mode.as_ref().map(|_| {
                diagnostics
                    .iter()
                    .filter(|d| d.starts_with("usage_ticket="))
                    .count()
            })
        });
        Self {
            degraded,
            cpu_bp: value("cpu_bp=").and_then(|v| v.parse().ok()),
            pressure_reason,
            admission_mode,
            active,
            uncertain: diagnostics
                .iter()
                .filter(|d| {
                    matches!(
                        d.as_str(),
                        "uncertain_external" | "uncertain_scope" | "uncertain_reservation"
                    )
                })
                .count(),
            available_bytes: available,
            margin_bytes: value("protected=")
                .and_then(|v| v.strip_suffix(" MiB"))
                .and_then(|v| v.trim().parse::<u64>().ok())
                .and_then(|mib| mib.checked_mul(1 << 20)),
        }
    }

    /// The health in a doctor reply, or `None` for any other reply.
    pub fn from_reply(reply: &Reply) -> Option<Self> {
        match reply {
            Reply::Doctor {
                degraded,
                diagnostics,
                available,
            } => Some(Self::parse(*available, *degraded, diagnostics)),
            _ => None,
        }
    }
}

/// Daemon error replies that callers act on.
///
/// Daemons send plain [`Reply::Error`] text. Classify it through
/// [`Reply::daemon_error`] instead of comparing literals at each call site.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DaemonError {
    /// An events cursor fell out of the retained window. Restart at 0.
    ExpiredCursor,
    /// The request is valid only on a reservation connection. Daemons
    /// without hello also send this for [`Request::Hello`].
    ReservationRequired,
}

impl DaemonError {
    /// The exact text the daemon sends.
    pub const fn message(self) -> &'static str {
        match self {
            Self::ExpiredCursor => "expired cursor; restart with after=0",
            Self::ReservationRequired => "reservation connection required",
        }
    }
}

impl Reply {
    /// Classify a known daemon error. Other replies and unknown errors are
    /// `None`.
    pub fn daemon_error(&self) -> Option<DaemonError> {
        let Self::Error(message) = self else {
            return None;
        };
        [DaemonError::ExpiredCursor, DaemonError::ReservationRequired]
            .into_iter()
            .find(|e| e.message() == message)
    }
}

/// One bounded, authenticated request/response with the daemon at `path`.
///
/// The socket must be a socket, not a symlink. A single total deadline of
/// `timeout` bounds the whole exchange, including sending the request and
/// receiving the reply. Errors keep their [`io::ErrorKind`] so callers can
/// classify them, for example with [`offline`], instead of matching text.
pub fn exchange(path: &Path, request: &Request, timeout: Duration) -> io::Result<Response> {
    crate::ipc::exchange_timeout(path, request, timeout)
}

/// [`exchange`] with this user's daemon and [`EXCHANGE_TIMEOUT`].
pub fn local(request: &Request) -> io::Result<Response> {
    exchange(
        &crate::runtime::existing_directory()?.join("socket"),
        request,
        EXCHANGE_TIMEOUT,
    )
}

/// [`local`] for a caller pinned to `host`. A reply from another host is
/// [`io::ErrorKind::InvalidData`].
pub fn pinned(host: &str, request: &Request) -> io::Result<Reply> {
    let response = local(request)?;
    if response.host != host {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "daemon host changed",
        ));
    }
    Ok(response.result)
}

/// The daemon is not running: its socket is missing or refuses connections.
pub fn offline(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn lines(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn hello_round_trips_and_older_shapes_still_parse() {
        let hello = Hello::current();
        assert_eq!(hello.version, PROTOCOL_VERSION);
        assert!(CAPABILITIES.iter().all(|c| hello.supports(c)));
        assert_eq!(Hello::decode(&hello.reply()), Some(hello.clone()));

        let wire = serde_json::to_string(&Hello::request()).unwrap();
        let back: Request = serde_json::from_str(&wire).unwrap();
        assert!(matches!(
            back,
            Request::Hello { version: PROTOCOL_VERSION, ref capabilities }
                if capabilities.len() == CAPABILITIES.len()
        ));
        // A peer that sends no capability list still parses.
        let bare: Request = serde_json::from_str(r#"{"Hello":{"version":7}}"#).unwrap();
        assert!(
            matches!(bare, Request::Hello { version: 7, ref capabilities } if capabilities.is_empty())
        );
        let reply =
            Reply::Read(serde_json::json!({"hello":{"version":2,"daemon_version":"9.9.9"}}));
        let older = Hello::decode(&reply).unwrap();
        assert_eq!((older.version, older.capabilities.len()), (2, 0));
    }

    #[test]
    fn hello_decode_rejects_other_replies() {
        for reply in [
            Reply::Error(DaemonError::ReservationRequired.message().into()),
            Reply::Ok,
            Reply::Read(serde_json::json!({"host":"h","revision":"r"})),
            Reply::Read(serde_json::json!({"hello":{"version":1,"daemon_version":" "}})),
            Reply::Read(serde_json::json!({"hello":"1"})),
        ] {
            assert_eq!(Hello::decode(&reply), None, "{reply:?}");
        }
    }

    #[test]
    fn hello_from_doctor_reads_legacy_markers() {
        let legacy = Hello::from_doctor(&lines(&["daemon_version=1.2.3", "process_roots=v1"]));
        assert_eq!(legacy.version, 0);
        assert_eq!(legacy.daemon_version, "1.2.3");
        assert!(legacy.supports(CAP_PROCESS_ROOTS));
        assert!(!legacy.supports(CAP_HELLO));
        let bare = Hello::from_doctor(&lines(&["process_roots=v2", "daemon_version="]));
        assert_eq!(bare.daemon_version, "unknown");
        assert!(!bare.supports(CAP_PROCESS_ROOTS));
    }

    #[test]
    fn health_parses_doctor_lines_without_inventing_values() {
        let diagnostics = lines(&[
            "cpu_bp=4200",
            "pressure=open",
            "pressure_reason=swap_floor_breached",
            "admission=adaptive max_active=2 cpu_gate=open cpu_high=85 cpu_low=65 backfill_mib=256 max_bypasses=3",
            "protected=2048 MiB",
            "usage_ticket=4 cpu_bp=10 rss_bytes=5 root_cpu_bp=1 root_rss_bytes=2 private_bytes=3",
            "usage_ticket=5 cpu_bp=unknown rss_bytes=unknown root_cpu_bp=unknown root_rss_bytes=unknown private_bytes=unknown",
            "uncertain_scope",
            "uncertain_reservation",
        ]);
        let health = Health::from_reply(&Reply::Doctor {
            degraded: true,
            diagnostics,
            available: Some(7 << 30),
        })
        .unwrap();
        assert_eq!(
            health,
            Health {
                degraded: true,
                cpu_bp: Some(4200),
                pressure_reason: Some("swap_floor_breached".into()),
                admission_mode: Some("adaptive".into()),
                active: Some(2),
                uncertain: 2,
                available_bytes: Some(7 << 30),
                margin_bytes: Some(2048 << 20),
            }
        );

        // Per-job usage never stands in for host CPU; unknown stays unknown.
        let sparse = Health::parse(
            None,
            false,
            &lines(&[
                "cpu_bp=unknown",
                "pressure=closed",
                "usage_ticket=1 cpu_bp=9",
            ]),
        );
        assert_eq!(sparse.cpu_bp, None);
        assert_eq!(sparse.pressure_reason.as_deref(), Some("closed"));
        assert_eq!(sparse.admission_mode, None);
        assert_eq!(sparse.active, None);
        assert_eq!(sparse.margin_bytes, None);
        assert_eq!(Health::parse(None, false, &[]), Health::default());

        let explicit = Health::parse(
            None,
            false,
            &lines(&["active=3", "admission=serial max_active=1", "pressure=open"]),
        );
        assert_eq!(explicit.active, Some(3));
        assert_eq!(explicit.admission_mode.as_deref(), Some("serial"));
        assert_eq!(explicit.pressure_reason.as_deref(), Some("calm"));
        assert_eq!(Health::from_reply(&Reply::Ok), None);
        let json = serde_json::to_value(&explicit).unwrap();
        let back: Health = serde_json::from_value(json).unwrap();
        assert_eq!(back, explicit);
        let minimal: Health = serde_json::from_str(r#"{"degraded":true}"#).unwrap();
        assert!(minimal.degraded && minimal.active.is_none());
    }

    #[test]
    fn daemon_errors_are_classified_once() {
        for e in [DaemonError::ExpiredCursor, DaemonError::ReservationRequired] {
            assert_eq!(Reply::Error(e.message().into()).daemon_error(), Some(e));
        }
        assert_eq!(Reply::Error("expired cursor".into()).daemon_error(), None);
        assert_eq!(Reply::Ok.daemon_error(), None);
    }

    #[test]
    fn exchange_is_bounded_and_classifies_failures() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        let missing = exchange(&path, &Request::Status, EXCHANGE_TIMEOUT).unwrap_err();
        assert!(offline(&missing));
        let zero = exchange(&path, &Request::Status, Duration::ZERO).unwrap_err();
        assert_eq!(zero.kind(), io::ErrorKind::InvalidInput);

        let file = dir.path().join("file");
        std::fs::write(&file, b"").unwrap();
        let not_socket = exchange(&file, &Request::Status, EXCHANGE_TIMEOUT).unwrap_err();
        assert_eq!(not_socket.kind(), io::ErrorKind::InvalidInput);
        assert!(!offline(&not_socket));

        let listener = UnixListener::bind(&path).unwrap();
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut answered, _) = listener.accept().unwrap();
            let request: Request = crate::ipc::receive(&mut answered).unwrap();
            assert!(matches!(request, Request::Hello { .. }));
            crate::ipc::send(
                &mut answered,
                &Response {
                    host: "h".into(),
                    result: Hello::current().reply(),
                },
            )
            .unwrap();
            // Accept and hold a second connection without answering.
            let (_silent, _) = listener.accept().unwrap();
            let _ = wait.recv();
        });
        let response = exchange(&path, &Hello::request(), EXCHANGE_TIMEOUT).unwrap();
        assert_eq!(response.host, "h");
        assert_eq!(Hello::decode(&response.result), Some(Hello::current()));
        let started = std::time::Instant::now();
        let silent = exchange(&path, &Request::Status, Duration::from_millis(50)).unwrap_err();
        assert!(matches!(
            silent.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
        done.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn exchange_and_exchange_timeout_reject_symlinked_socket_and_zero() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("socket");
        let _listener = UnixListener::bind(&socket).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&socket, &link).unwrap();

        for error in [
            exchange(&link, &Request::Status, EXCHANGE_TIMEOUT).unwrap_err(),
            crate::ipc::exchange_timeout(&link, &Request::Status, EXCHANGE_TIMEOUT).unwrap_err(),
        ] {
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
        for error in [
            exchange(&socket, &Request::Status, Duration::ZERO).unwrap_err(),
            crate::ipc::exchange_timeout(&socket, &Request::Status, Duration::ZERO).unwrap_err(),
        ] {
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn exchange_enforces_one_total_deadline_on_trickled_reply() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut answered, _) = listener.accept().unwrap();
            let _: Request = crate::ipc::receive(&mut answered).unwrap();
            let payload = serde_json::to_vec(&Response {
                host: "h".into(),
                result: Reply::Ok,
            })
            .unwrap();
            let mut frame = Vec::with_capacity(9 + payload.len());
            frame.extend_from_slice(b"PUFF");
            frame.push(2);
            frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            frame.extend_from_slice(&payload);
            use std::io::Write;
            for chunk in frame.chunks(8) {
                std::thread::sleep(Duration::from_millis(55));
                if answered.write_all(chunk).is_err() {
                    break;
                }
            }
        });
        let started = std::time::Instant::now();
        let error = exchange(&path, &Request::Status, Duration::from_millis(150)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
        server.join().unwrap();
    }
}
