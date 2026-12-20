//! Versioned, size-bounded Unix socket framing and peer authentication.
//!
//! Wire format (big-endian):
//!
//! ```text
//! +--------+---------+----------------+----------------------+
//! | magic  | version | payload length | UTF-8 JSON payload   |
//! | 4 bytes| 1 byte  | 4 bytes (u32)  | 0..=65536 bytes      |
//! +--------+---------+----------------+----------------------+
//! ```
//!
//! The magic is `b"PUFF"` and the only supported protocol version is `2`.
//! Any malformed, oversized or unsupported frame is rejected with an
//! `io::ErrorKind::InvalidData` error; truncation or a clean peer shutdown surfaces as
//! `io::ErrorKind::UnexpectedEof` from the standard read helpers.

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// Maximum accepted JSON payload length in bytes (64 KiB).
pub const MAX_FRAME_BYTES: usize = 64 * 1024;

const MAGIC: [u8; 4] = *b"PUFF";
const VERSION: u8 = 2;
const HEADER_LEN: usize = 4 + 1 + 4;

/// Serialize `value` as JSON and write one framed message to `stream`.
///
/// Fails with `io::ErrorKind::InvalidInput` before touching the stream if the
/// encoded JSON payload would exceed [`MAX_FRAME_BYTES`]. Transport failures are
/// returned as their underlying `io::Error`.
pub fn send<T: serde::Serialize>(stream: &mut UnixStream, value: &T) -> io::Result<()> {
    let payload = serde_json::to_vec(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "IPC payload of {} bytes exceeds maximum of {MAX_FRAME_BYTES} bytes",
                payload.len()
            ),
        ));
    }

    let mut header = [0u8; HEADER_LEN];
    header[..4].copy_from_slice(&MAGIC);
    header[4] = VERSION;
    header[5..9].copy_from_slice(&(payload.len() as u32).to_be_bytes());

    stream.write_all(&header)?;
    stream.write_all(&payload)?;
    stream.flush()
}

/// Read exactly one framed message from `stream` and deserialize it as `T`.
///
/// The payload length is validated against [`MAX_FRAME_BYTES`] before any
/// payload allocation, so oversized headers are rejected without buffering the
/// advertised body. Malformed magic, an unsupported version, invalid JSON or a
/// payload that does not match `T` yield `io::ErrorKind::InvalidData`.
pub fn receive<T: serde::de::DeserializeOwned>(stream: &mut UnixStream) -> io::Result<T> {
    decode(stream)
}

pub(crate) fn readable(stream: &UnixStream, deadline: Instant) -> io::Result<bool> {
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: fd is a single initialized descriptor borrowed for this call.
        match unsafe { libc::poll(&mut fd, 1, ms) } {
            0 => continue,
            -1 => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
            _ => return Ok(Instant::now() < deadline),
        }
    }
}

pub fn receive_with_deadline<T: serde::de::DeserializeOwned>(
    stream: &mut UnixStream,
    deadline: Instant,
) -> io::Result<T> {
    struct Reader<'a>(&'a mut UnixStream, Instant);
    impl Read for Reader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !readable(self.0, self.1)? {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.0.read(buf)
        }
    }
    decode(&mut Reader(stream, deadline))
}

pub fn exchange_timeout(
    path: &std::path::Path,
    req: &crate::protocol::Request,
    timeout: Duration,
) -> io::Result<crate::protocol::Response> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let mut stream = UnixStream::connect(path)?;
    authenticate(&stream)?;
    stream.set_write_timeout(Some(
        deadline
            .checked_duration_since(Instant::now())
            .ok_or(io::ErrorKind::TimedOut)?,
    ))?;
    send(&mut stream, req)?;
    receive_with_deadline(&mut stream, deadline)
}

fn decode<T: serde::de::DeserializeOwned>(stream: &mut impl Read) -> io::Result<T> {
    let mut header = [0u8; HEADER_LEN];
    stream.read_exact(&mut header)?;

    if header[..4] != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid IPC frame magic",
        ));
    }
    if header[4] != VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported IPC protocol version {}", header[4]),
        ));
    }

    let length = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if length > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("IPC frame length {length} exceeds maximum of {MAX_FRAME_BYTES} bytes"),
        ));
    }

    let mut payload = vec![0u8; length];
    stream.read_exact(&mut payload)?;
    serde_json::from_slice(&payload).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid IPC JSON payload: {error}"),
        )
    })
}

/// Authenticate the peer of a connected Unix stream and return its process ID.
///
/// The peer's user identifier must equal the effective user identifier of the
/// current process; otherwise `io::ErrorKind::PermissionDenied` is returned.
/// On Linux this uses `SO_PEERCRED`; on macOS it uses `getpeereid` for the
/// peer UID followed by `getsockopt(SOL_LOCAL, LOCAL_PEERPID)` for the peer
/// PID. Other platforms return `io::ErrorKind::Unsupported`.
pub fn authenticate(stream: &UnixStream) -> io::Result<u32> {
    #[cfg(target_os = "linux")]
    {
        linux::authenticate(stream)
    }
    #[cfg(target_os = "macos")]
    {
        macos::authenticate(stream)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = stream;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "peer credential inspection is only supported on Linux and macOS",
        ))
    }
}

/// Report whether the peer end of `stream` is still connected.
///
/// Uses a nonblocking one-byte `recv(..., MSG_PEEK | MSG_DONTWAIT)` so that no
/// bytes are consumed from the receive queue and the stream's own blocking mode
/// is left untouched. Returns `Ok(false)` when the peer has closed its end (a
/// zero-length peek or a disconnected socket error), and `Ok(true)` while the
/// peer is open, including when no data is currently readable.
pub fn connected(stream: &UnixStream) -> io::Result<bool> {
    let fd = stream.as_raw_fd();
    loop {
        let mut byte = 0u8;
        let result = unsafe {
            libc::recv(
                fd,
                (&mut byte as *mut u8).cast::<libc::c_void>(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if result > 0 {
            return Ok(true);
        }
        if result == 0 {
            return Ok(false);
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(true),
            io::ErrorKind::NotConnected | io::ErrorKind::BrokenPipe => return Ok(false),
            _ => return Err(error),
        }
    }
}

fn verify_peer_uid(peer_uid: libc::uid_t) -> io::Result<()> {
    let effective_uid = unsafe { libc::geteuid() };
    if peer_uid != effective_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("peer uid {peer_uid} does not match effective uid {effective_uid}"),
        ));
    }
    Ok(())
}

fn peer_pid(pid: libc::pid_t) -> io::Result<u32> {
    if pid <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "peer did not report a valid process id",
        ));
    }
    Ok(pid as u32)
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{peer_pid, verify_peer_uid};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    pub fn authenticate(stream: &UnixStream) -> io::Result<u32> {
        let fd = stream.as_raw_fd();
        let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
        let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let result = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut credentials as *mut libc::ucred).cast::<libc::c_void>(),
                &mut length,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        if length as usize != std::mem::size_of::<libc::ucred>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected SO_PEERCRED length",
            ));
        }
        verify_peer_uid(credentials.uid)?;
        peer_pid(credentials.pid)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{peer_pid, verify_peer_uid};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    const SOL_LOCAL: libc::c_int = 0;
    const LOCAL_PEERPID: libc::c_int = 2;

    pub fn authenticate(stream: &UnixStream) -> io::Result<u32> {
        let fd = stream.as_raw_fd();

        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        let result = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        verify_peer_uid(uid)?;

        let mut pid: libc::pid_t = 0;
        let mut length = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        let result = unsafe {
            libc::getsockopt(
                fd,
                SOL_LOCAL,
                LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast::<libc::c_void>(),
                &mut length,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        if length as usize != std::mem::size_of::<libc::pid_t>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected LOCAL_PEERPID length",
            ));
        }
        peer_pid(pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use std::thread;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Fixture {
        id: u64,
        name: String,
        tags: Vec<String>,
    }

    #[test]
    fn trickling_header_and_payload_share_one_deadline() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let data = raw_frame(VERSION, b"true");
        let deadline = Instant::now() + Duration::from_millis(150);
        let writer = thread::spawn(move || {
            for chunk in data.chunks(5) {
                thread::sleep(Duration::from_millis(65));
                let _ = server.write_all(chunk);
            }
        });
        assert_eq!(
            receive_with_deadline::<bool>(&mut client, deadline)
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        writer.join().unwrap();
    }

    fn raw_frame(version: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(HEADER_LEN + payload.len());
        frame.extend_from_slice(&MAGIC);
        frame.push(version);
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    fn write_raw(bytes: &[u8]) -> UnixStream {
        let (mut writer, reader) = UnixStream::pair().expect("socket pair");
        writer.write_all(bytes).expect("write raw frame");
        drop(writer);
        reader
    }

    #[test]
    fn round_trip_serializes_and_deserializes() {
        let value = Fixture {
            id: 42,
            name: "synthetic".to_string(),
            tags: vec!["alpha".to_string(), "beta".to_string()],
        };
        let (mut writer, mut reader) = UnixStream::pair().expect("socket pair");
        thread::scope(|scope| {
            let sender = scope.spawn(|| send(&mut writer, &value));
            let received: Fixture = receive(&mut reader).expect("receive fixture");
            sender.join().expect("sender thread").expect("send fixture");
            assert_eq!(received, value);
        });
    }

    #[test]
    fn round_trip_supports_multiple_messages_in_order() {
        let (mut writer, mut reader) = UnixStream::pair().expect("socket pair");
        thread::scope(|scope| {
            let sender = scope.spawn(|| {
                send(&mut writer, &1u32)?;
                send(&mut writer, &"second".to_string())?;
                send(&mut writer, &vec![true, false])
            });
            assert_eq!(receive::<u32>(&mut reader).unwrap(), 1);
            assert_eq!(receive::<String>(&mut reader).unwrap(), "second");
            assert_eq!(
                receive::<Vec<bool>>(&mut reader).unwrap(),
                vec![true, false]
            );
            sender
                .join()
                .expect("sender thread")
                .expect("send messages");
        });
    }

    #[test]
    fn send_accepts_payload_at_exact_limit() {
        // A JSON string adds two quote bytes, so 65534 bytes of content encode
        // to exactly MAX_FRAME_BYTES.
        let value = "a".repeat(MAX_FRAME_BYTES - 2);
        assert_eq!(serde_json::to_vec(&value).unwrap().len(), MAX_FRAME_BYTES);
        let (mut writer, mut reader) = UnixStream::pair().expect("socket pair");
        thread::scope(|scope| {
            let sender = scope.spawn(|| send(&mut writer, &value));
            let received: String = receive(&mut reader).expect("receive boundary payload");
            sender
                .join()
                .expect("sender thread")
                .expect("send boundary payload");
            assert_eq!(received, value);
        });
    }

    #[test]
    fn send_rejects_payload_over_limit_without_writing() {
        let value = "a".repeat(MAX_FRAME_BYTES - 1);
        assert!(serde_json::to_vec(&value).unwrap().len() > MAX_FRAME_BYTES);
        let (mut writer, mut reader) = UnixStream::pair().expect("socket pair");
        let error = send(&mut writer, &value).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(connected(&reader).unwrap());
        drop(writer);
        assert_eq!(
            receive::<String>(&mut reader).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn receive_rejects_oversized_declared_length_before_reading_body() {
        let mut header = [0u8; HEADER_LEN];
        header[..4].copy_from_slice(&MAGIC);
        header[4] = VERSION;
        header[5..9].copy_from_slice(&((MAX_FRAME_BYTES + 1) as u32).to_be_bytes());
        let mut reader = write_raw(&header);
        let error = receive::<String>(&mut reader).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn receive_rejects_bad_magic() {
        let mut frame = raw_frame(VERSION, b"1");
        frame[0] = b'X';
        let mut reader = write_raw(&frame);
        let error = receive::<u32>(&mut reader).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn receive_rejects_unsupported_version() {
        let frame = raw_frame(VERSION + 1, b"1");
        let mut reader = write_raw(&frame);
        let error = receive::<u32>(&mut reader).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn receive_rejects_invalid_json() {
        let frame = raw_frame(VERSION, b"{not json");
        let mut reader = write_raw(&frame);
        let error = receive::<serde_json::Value>(&mut reader).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn receive_rejects_empty_payload() {
        let frame = raw_frame(VERSION, b"");
        let mut reader = write_raw(&frame);
        let error = receive::<u32>(&mut reader).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn receive_rejects_type_mismatch() {
        let frame = raw_frame(VERSION, br#""text""#);
        let mut reader = write_raw(&frame);
        let error = receive::<u32>(&mut reader).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn receive_reports_disconnect_before_header() {
        let (writer, mut reader) = UnixStream::pair().expect("socket pair");
        drop(writer);
        let error = receive::<u32>(&mut reader).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn receive_reports_truncated_header() {
        let mut reader = write_raw(&MAGIC[..2]);
        let error = receive::<u32>(&mut reader).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn receive_reports_truncated_payload() {
        let mut header = [0u8; HEADER_LEN];
        header[..4].copy_from_slice(&MAGIC);
        header[4] = VERSION;
        header[5..9].copy_from_slice(&10u32.to_be_bytes());
        let mut bytes = header.to_vec();
        bytes.extend_from_slice(b"\"ab");
        let mut reader = write_raw(&bytes);
        let error = receive::<String>(&mut reader).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn connected_does_not_consume_pending_bytes() {
        let value = Fixture {
            id: 7,
            name: "peek".to_string(),
            tags: vec![],
        };
        let (mut writer, mut reader) = UnixStream::pair().expect("socket pair");
        thread::scope(|scope| {
            let sender = scope.spawn(|| send(&mut writer, &value));
            assert!(connected(&reader).unwrap());
            assert!(connected(&reader).unwrap());
            let received: Fixture = receive(&mut reader).expect("receive after peek");
            sender.join().expect("sender thread").expect("send fixture");
            assert_eq!(received, value);
        });
    }

    #[test]
    fn connected_tracks_peer_shutdown() {
        let (writer, reader) = UnixStream::pair().expect("socket pair");
        assert!(connected(&reader).unwrap());
        assert!(connected(&reader).unwrap());
        drop(writer);
        assert!(!connected(&reader).unwrap());
    }

    #[test]
    fn authenticate_returns_current_pid_and_accepts_same_uid() {
        let (left, right) = UnixStream::pair().expect("socket pair");
        let expected = std::process::id();
        assert_eq!(authenticate(&left).unwrap(), expected);
        assert_eq!(authenticate(&right).unwrap(), expected);
    }

    #[test]
    fn verify_peer_uid_rejects_mismatched_uid() {
        let effective = unsafe { libc::geteuid() };
        verify_peer_uid(effective).expect("effective uid accepted");
        let different = effective.wrapping_add(1);
        if different != effective {
            let error = verify_peer_uid(different).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn peer_pid_rejects_non_positive_values() {
        assert_eq!(peer_pid(1).unwrap(), 1);
        assert_eq!(peer_pid(0).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(peer_pid(-1).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
