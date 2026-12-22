//! Reservation for a Docker build whose engine lives outside this host.
//!
//! On macOS every engine runs in a virtual machine with a fixed memory limit
//! or on another host. A build can only make that machine grow up to its
//! limit, so the fixed baseline used for a native Linux engine asks for memory
//! that the build cannot use and may never be admitted.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MIB: u64 = 1024 * 1024;
/// Client, context upload and image export on this host.
const CLIENT_BYTES: u64 = 512 * MIB;
const TIMEOUT: Duration = Duration::from_millis(500);
const MAX_REPLY: u64 = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum Endpoint {
    Socket(PathBuf),
    Remote,
    Unknown,
}

/// What Docker would read to choose an engine.
struct Settings {
    host: Option<OsString>,
    context: Option<OsString>,
    directory: Option<PathBuf>,
}

impl Settings {
    fn from_environment() -> Self {
        let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
        Self {
            host: set("DOCKER_HOST"),
            context: set("DOCKER_CONTEXT"),
            directory: set("DOCKER_CONFIG")
                .map(PathBuf::from)
                .or_else(|| Some(PathBuf::from(set("HOME")?).join(".docker"))),
        }
    }
}

/// Bytes to reserve for a Docker build, or `fixed` when the engine cannot be
/// measured. `args` excludes the executable name.
pub(crate) fn reservation(args: &[OsString], fixed: u64) -> u64 {
    if !cfg!(target_os = "macos") {
        return fixed;
    }
    match endpoint(args, Settings::from_environment()) {
        Endpoint::Remote => CLIENT_BYTES.min(fixed),
        Endpoint::Unknown => fixed,
        Endpoint::Socket(path) => match engine_memory(&path) {
            Ok(limit) => growth(limit, machine_bytes(), fixed),
            // Without an engine the build stops at once.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                CLIENT_BYTES.min(fixed)
            }
            Err(_) => fixed,
        },
    }
}

/// What the machine can still grow, plus the client. Never above `fixed`.
fn growth(limit: u64, resident: u64, fixed: u64) -> u64 {
    limit
        .saturating_sub(resident)
        .saturating_add(CLIENT_BYTES)
        .div_ceil(MIB)
        .saturating_mul(MIB)
        .min(fixed)
}

/// Memory already held by the engine's machine. With several recognized
/// machines the smallest one is used, which can only reserve too much. The
/// reading is taken at submission. A machine that gives memory back while its
/// build waits can later grow past the reservation.
#[cfg(target_os = "macos")]
fn machine_bytes() -> u64 {
    crate::observation::macos::smallest_virtual_machine().unwrap_or(0)
}
#[cfg(not(target_os = "macos"))]
fn machine_bytes() -> u64 {
    0
}

fn endpoint(args: &[OsString], settings: Settings) -> Endpoint {
    let (host, context) = global_options(args);
    if let Some(host) = host.or_else(|| context.is_none().then(|| settings.host.clone()).flatten())
    {
        return parse_host(&host);
    }
    let Some(directory) = settings.directory else {
        return Endpoint::Unknown;
    };
    let context = context.or(settings.context).or_else(|| {
        #[derive(Deserialize)]
        struct Config {
            #[serde(rename = "currentContext")]
            current: Option<String>,
        }
        let text = std::fs::read(directory.join("config.json")).ok()?;
        let config: Config = serde_json::from_slice(&text).ok()?;
        config.current.map(OsString::from)
    });
    match context {
        Some(name) if !name.is_empty() && name != "default" => {
            context_host(&directory, &name).map_or(Endpoint::Unknown, |host| parse_host(&host))
        }
        _ => Endpoint::Socket("/var/run/docker.sock".into()),
    }
}

/// `--host` and `--context` given before the subcommand.
fn global_options(args: &[OsString]) -> (Option<OsString>, Option<OsString>) {
    let (mut host, mut context) = (None, None);
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        let bytes = arg.as_bytes();
        if !bytes.starts_with(b"-") {
            break;
        }
        let attached = |name: &str| {
            bytes
                .strip_prefix(name.as_bytes())
                .and_then(|rest| rest.strip_prefix(b"="))
                .map(|value| OsStr::from_bytes(value).to_owned())
        };
        if let Some(value) = attached("--host") {
            host = Some(value);
        } else if let Some(value) = attached("--context") {
            context = Some(value);
        } else if crate::adapters::docker_option_takes_value(arg) {
            let value = args.get(index + 1).cloned();
            match bytes {
                b"-H" | b"--host" => host = value,
                b"-c" | b"--context" => context = value,
                _ => {}
            }
            index += 1;
        }
        index += 1;
    }
    (host, context)
}

fn parse_host(host: &OsStr) -> Endpoint {
    let bytes = host.as_bytes();
    if let Some(path) = bytes.strip_prefix(b"unix://") {
        return Endpoint::Socket(PathBuf::from(OsStr::from_bytes(path)));
    }
    let local = [&b"localhost"[..], b"127.0.0.1", b"[::1]"];
    for scheme in [&b"tcp://"[..], b"ssh://", b"https://", b"http://"] {
        if let Some(address) = bytes.strip_prefix(scheme) {
            let address = address
                .iter()
                .position(|byte| *byte == b'@')
                .map_or(address, |at| &address[at + 1..]);
            return if local.iter().any(|name| address.starts_with(name)) {
                Endpoint::Unknown
            } else {
                Endpoint::Remote
            };
        }
    }
    Endpoint::Unknown
}

/// Docker stores each context under the SHA-256 of its name.
fn context_host(directory: &Path, name: &OsStr) -> Option<OsString> {
    let digest = Sha256::digest(name.as_bytes());
    let id: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let text = std::fs::read(directory.join("contexts/meta").join(id).join("meta.json")).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&text).ok()?;
    Some(value["Endpoints"]["docker"]["Host"].as_str()?.into())
}

/// Ask the engine for its total memory, the limit of its machine.
fn engine_memory(socket: &Path) -> io::Result<u64> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    // HTTP/1.0 keeps the reply unchunked and closes the connection.
    stream.write_all(b"GET /info HTTP/1.0\r\nHost: docker\r\n\r\n")?;
    let mut reply = Vec::new();
    let started = std::time::Instant::now();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        match stream.read(&mut chunk)? {
            0 => break,
            n => reply.extend_from_slice(&chunk[..n]),
        }
        if reply.len() as u64 > MAX_REPLY || started.elapsed() > TIMEOUT {
            return Err(io::ErrorKind::TimedOut.into());
        }
    }
    parse_memory(&reply).ok_or_else(|| io::ErrorKind::InvalidData.into())
}

fn parse_memory(reply: &[u8]) -> Option<u64> {
    let split = reply.windows(4).position(|part| part == b"\r\n\r\n")?;
    let status = reply.split(|byte| *byte == b' ').nth(1)?;
    if status != b"200" {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&reply[split + 4..]).ok()?;
    value["MemTotal"].as_u64().filter(|bytes| *bytes > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }
    fn settings(directory: &Path) -> Settings {
        Settings {
            host: None,
            context: None,
            directory: Some(directory.to_owned()),
        }
    }

    #[test]
    fn reserves_what_the_machine_can_still_grow() {
        let fixed = 6144 * MIB;
        assert_eq!(growth(3918 * MIB, 1402 * MIB, fixed), 3028 * MIB);
        assert_eq!(growth(3918 * MIB, 5000 * MIB, fixed), CLIENT_BYTES);
        assert_eq!(growth(32_768 * MIB, 0, fixed), fixed);
        assert_eq!(growth(u64::MAX, 0, fixed), fixed);
    }

    #[test]
    fn chooses_the_engine_like_the_docker_command() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let socket = |path: &str| Endpoint::Socket(path.into());
        let pick = |items: &[&str], settings| endpoint(&args(items), settings);
        assert_eq!(
            pick(&["build", "."], settings(root)),
            socket("/var/run/docker.sock")
        );
        // sha256("desktop-linux")
        let id = "fe9c6bd7a66301f49ca9b6a70b217107cd1284598bfc254700c989b916da791e";
        let meta = root.join("contexts/meta").join(id);
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::write(
            meta.join("meta.json"),
            r#"{"Endpoints":{"docker":{"Host":"unix:///run/engine.sock"}}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("config.json"),
            r#"{"currentContext":"desktop-linux"}"#,
        )
        .unwrap();
        assert_eq!(pick(&["build"], settings(root)), socket("/run/engine.sock"));
        assert_eq!(
            pick(&["--context", "default", "build"], settings(root)),
            socket("/var/run/docker.sock")
        );
        assert_eq!(
            pick(&["--context=missing", "build"], settings(root)),
            Endpoint::Unknown
        );
        // -c after the subcommand means CPU shares.
        assert_eq!(
            pick(&["build", "-c", "missing"], settings(root)),
            socket("/run/engine.sock")
        );
        assert_eq!(
            pick(&["-H", "ssh://me@builder", "build"], settings(root)),
            Endpoint::Remote
        );
        let host = Settings {
            host: Some("tcp://127.0.0.1:2375".into()),
            ..settings(root)
        };
        assert_eq!(pick(&["build"], host), Endpoint::Unknown);
        let host = Settings {
            host: Some("tcp://builder:2376".into()),
            ..settings(root)
        };
        assert_eq!(pick(&["build"], host), Endpoint::Remote);
    }

    #[test]
    fn reads_memory_from_a_synthetic_engine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engine");
        assert_eq!(
            engine_memory(&path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            for body in [Some("{\"MemTotal\":4108320768}"), Some("[]"), None] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 256];
                let read = stream.read(&mut request).unwrap();
                assert!(request[..read].starts_with(b"GET /info HTTP/1.0\r\n"));
                if let Some(body) = body {
                    write!(stream, "HTTP/1.0 200 OK\r\nServer: x\r\n\r\n{body}").unwrap();
                } else {
                    std::thread::sleep(TIMEOUT * 2);
                }
            }
        });
        assert_eq!(engine_memory(&path).unwrap(), 4_108_320_768);
        assert_eq!(
            engine_memory(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let silent = engine_memory(&path).unwrap_err().kind();
        assert!(matches!(
            silent,
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
        server.join().unwrap();
        assert_eq!(
            parse_memory(b"HTTP/1.0 503 No\r\n\r\n{\"MemTotal\":9}"),
            None
        );
    }
}
