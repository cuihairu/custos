//! `custos-ipc` — the local engine IPC face (setux-002 deliverable 1).
//!
//! A private, local-only channel between the headless engine (`custos
//! start`) and its desktop companions (tray, settings panel): length
//! prefixed JSON frames over a local socket. This is *not* a public
//! protocol and has nothing to do with rmcp — the unix socket file is
//! 0600 and lives in a root-owned or user-runtime directory, so the
//! transport is trust-on-locality. On Windows the same wire protocol runs
//! over named pipes (the local equivalent; a per-user namespace).
//!
//! Frame layout: 4-byte big-endian payload length, then the JSON payload
//! as UTF-8. Payloads are bounded by [`MAX_FRAME`] so a malformed peer
//! cannot make the reader allocate unboundedly.
//!
//! ```text
//! request  {"id":1,"method":"status","params":{}}
//! response {"id":1,"ok":true,"result":{...}}
//! response {"id":1,"ok":false,"error":"..."}
//! ```

use interprocess::local_socket::Name;
#[cfg(not(windows))]
use interprocess::local_socket::ToFsName as _;
#[cfg(windows)]
use interprocess::local_socket::ToNsName as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;
use std::path::PathBuf;

/// Hard cap for a single frame payload (1 MiB): settings candidates and
/// status snapshots are far below this; anything larger is malformed.
pub const MAX_FRAME: u32 = 1024 * 1024;

/// How the peer identifies requests/responses that share one connection.
pub type CorrelationId = u64;

/// A request frame from a client (tray, settings panel).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: CorrelationId,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// A response frame from the engine. `ok` picks the arm; exactly one of
/// `result`/`error` is meaningful.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: CorrelationId,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    pub fn success(id: CorrelationId, result: Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn failure(id: CorrelationId, error: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(error.into()),
        }
    }
}

/// Framing error cases, kept distinguishable so callers can react to a
/// dead engine versus a protocol violation.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("frame of {0} bytes exceeds the {1}-byte cap")]
    Oversized(u32, u32),
    #[error("connection closed by peer")]
    Closed,
    #[error("payload is not valid utf-8")]
    NotUtf8,
    #[error("payload is not valid JSON: {0}")]
    NotJson(#[from] serde_json::Error),
}

/// Read one length-prefixed frame; returns the raw JSON payload bytes.
pub fn read_frame(stream: &mut impl std::io::Read) -> Result<Vec<u8>, FrameError> {
    let mut len_bytes = [0u8; 4];
    read_exact_or_closed(stream, &mut len_bytes)?;
    let len = u32::from_be_bytes(len_bytes);
    if len > MAX_FRAME {
        return Err(FrameError::Oversized(len, MAX_FRAME));
    }
    let mut payload = vec![0u8; len as usize];
    read_exact_or_closed(stream, &mut payload)?;
    String::from_utf8(payload)
        .map(String::into_bytes)
        .map_err(|_| FrameError::NotUtf8)
}

/// Like `read_exact`, but a clean EOF before any byte is a [`FrameError::
/// Closed`] (the normal end of a client session), while a mid-frame EOF is
/// an io error (a truncated frame).
fn read_exact_or_closed(stream: &mut impl std::io::Read, buf: &mut [u8]) -> Result<(), FrameError> {
    let mut filled = 0;
    while filled < buf.len() {
        match stream.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Err(FrameError::Closed),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "frame truncated mid-payload",
                )
                .into())
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Write one length-prefixed frame.
pub fn write_frame(stream: &mut impl std::io::Write, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame payload too large"))?;
    stream.write_all(&len.to_be_bytes())?;
    stream.write_all(payload)?;
    stream.flush()
}

/// Serialize and send a [`Request`] frame.
pub fn write_request(
    stream: &mut impl std::io::Write,
    request: &Request,
) -> Result<(), FrameError> {
    let payload = serde_json::to_vec(request)?;
    write_frame(stream, &payload)?;
    Ok(())
}

/// Read and decode one frame as a [`Response`].
pub fn read_response(stream: &mut impl std::io::Read) -> Result<Response, FrameError> {
    let payload = read_frame(stream)?;
    Ok(serde_json::from_slice(&payload)?)
}

/// Resolve the socket path for the current environment:
///
/// 1. `$CUSTOS_SOCKET` (explicit override; tests and multi-instance setups),
/// 2. `/run/custos/custos.sock` when the parent directory exists (system
///    service on Linux and friends),
/// 3. `$XDG_RUNTIME_DIR/custos.sock` (desktop user session),
/// 4. `/tmp/custos-<uid>.sock` (last resort; per-uid to keep untrusted /tmp
///    from becoming a squatting surface), or the Windows temp directory,
///    where AF_UNIX has no /run or XDG convention.
///
/// The dependency-injected core (`lookup`, `uid`, `run_dir_exists`) is what
/// tests exercise; [`socket_path`] is the thin environment wrapper.
pub fn resolve_socket_path(
    lookup: impl Fn(&str) -> Option<String>,
    uid: Option<u32>,
    run_dir_exists: bool,
    temp_dir: PathBuf,
) -> PathBuf {
    if let Some(p) = lookup("CUSTOS_SOCKET") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    if run_dir_exists {
        return PathBuf::from("/run/custos/custos.sock");
    }
    if let Some(dir) = lookup("XDG_RUNTIME_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir).join("custos.sock");
        }
    }
    match uid {
        Some(uid) => temp_dir.join(format!("custos-{uid}.sock")),
        None => temp_dir.join("custos.sock"),
    }
}

/// [`resolve_socket_path`] against the real process environment.
#[cfg(not(windows))]
pub fn socket_path() -> PathBuf {
    let lookup = |key: &str| std::env::var(key).ok();
    resolve_socket_path(
        lookup,
        current_uid(),
        std::path::Path::new("/run/custos").is_dir(),
        std::env::temp_dir(),
    )
}

#[cfg(unix)]
fn current_uid() -> Option<u32> {
    // SAFETY: getuid is thread-safe and cannot fail.
    Some(unsafe { libc::getuid() })
}

#[cfg(not(unix))]
fn current_uid() -> Option<u32> {
    None
}

/// The local-socket name used for bind/connect: an absolute unix socket
/// path on unix-like systems (see [`socket_path`]), a plain pipe name on
/// Windows (interprocess maps namespaced names to `\\.\pipe\<name>`; a
/// filesystem-style path is not a valid pipe name there).
pub fn socket_name() -> String {
    #[cfg(not(windows))]
    {
        socket_path().display().to_string()
    }
    #[cfg(windows)]
    {
        match std::env::var("CUSTOS_SOCKET") {
            Ok(s) if !s.trim().is_empty() => s,
            _ => "custos.sock".to_owned(),
        }
    }
}

/// Convert a user-facing path into the platform's local-socket [`Name`]:
/// filesystem-path names on unix, namespaced (pipe) names on Windows
/// (namespaced names are the `to_ns_name` family there; the pipe prefix
/// `\\.\pipe\` is added by the mapping).
pub(crate) fn to_local_name(path: &std::path::Path) -> io::Result<Name<'static>> {
    let raw = path.display().to_string();
    #[cfg(not(windows))]
    return raw.to_fs_name::<interprocess::local_socket::GenericFilePath>();
    #[cfg(windows)]
    return raw.to_ns_name::<interprocess::local_socket::GenericNamespaced>();
}

pub mod client;
pub mod server;

pub use client::IpcClient;
pub use server::{Handler, IpcServer};

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn path_of(env: &[(&str, &str)], uid: Option<u32>, run_dir_exists: bool) -> PathBuf {
        let lookup = |key: &str| {
            env.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        };
        resolve_socket_path(lookup, uid, run_dir_exists, PathBuf::from("/tmp"))
    }

    #[test]
    fn explicit_env_override_wins() {
        let p = path_of(
            &[
                ("CUSTOS_SOCKET", "/x/custom.sock"),
                ("XDG_RUNTIME_DIR", "/y"),
            ],
            Some(7),
            true,
        );
        assert_eq!(p, PathBuf::from("/x/custom.sock"));
    }

    #[test]
    fn blank_env_is_ignored() {
        let p = path_of(
            &[("CUSTOS_SOCKET", "  "), ("XDG_RUNTIME_DIR", "/y")],
            Some(7),
            false,
        );
        assert_eq!(p, PathBuf::from("/y/custos.sock"));
    }

    #[test]
    fn run_dir_beats_xdg() {
        let p = path_of(&[("XDG_RUNTIME_DIR", "/y")], Some(7), true);
        assert_eq!(p, PathBuf::from("/run/custos/custos.sock"));
    }

    #[test]
    fn xdg_without_run_dir() {
        let p = path_of(&[], Some(7), false);
        assert_eq!(p, PathBuf::from("/tmp/custos-7.sock"));
    }

    #[test]
    fn no_uid_lands_on_anonymous_temp_path() {
        let p = path_of(&[], None, false);
        assert_eq!(p, PathBuf::from("/tmp/custos.sock"));
    }

    #[test]
    fn frames_roundtrip_exact_bytes() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"hello").unwrap();
        assert_eq!(buf, &[0, 0, 0, 5, b'h', b'e', b'l', b'l', b'o']);
        let out = read_frame(&mut Cursor::new(&buf)).unwrap();
        assert_eq!(out, b"hello".to_vec());
    }

    #[test]
    fn oversized_frame_is_rejected_before_allocation() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"").unwrap();
        // Rewrite the length prefix to a bogus huge value.
        buf[0..4].copy_from_slice(&(MAX_FRAME + 1).to_be_bytes());
        match read_frame(&mut Cursor::new(&buf)) {
            Err(FrameError::Oversized(len, cap)) => {
                assert_eq!(len, MAX_FRAME + 1);
                assert_eq!(cap, MAX_FRAME);
            }
            other => panic!("expected Oversized, got {other:?}"),
        }
    }

    #[test]
    fn empty_then_eof_is_closed_not_truncated() {
        let empty: &[u8] = &[];
        match read_frame(&mut Cursor::new(empty)) {
            Err(FrameError::Closed) => {}
            other => panic!("expected Closed, got {other:?}"),
        }
    }

    #[test]
    fn truncated_payload_is_an_io_error() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"abcdef").unwrap();
        buf.pop(); // cut the last payload byte
        match read_frame(&mut Cursor::new(&buf)) {
            Err(FrameError::Io(e)) => {
                assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
            }
            other => panic!("expected io error, got {other:?}"),
        }
    }

    #[test]
    fn request_and_response_encode_decode() {
        let req = Request {
            id: 3,
            method: "status".into(),
            params: serde_json::json!({}),
        };
        let mut buf = Vec::new();
        write_request(&mut buf, &req).unwrap();
        // A request frame is read back as generic JSON, then the client-side
        // helper decodes responses; here just verify it parses as a Request.
        let payload = read_frame(&mut Cursor::new(&buf)).unwrap();
        let back: Request = serde_json::from_slice(&payload).unwrap();
        assert_eq!(back.id, 3);
        assert_eq!(back.method, "status");

        let resp = Response::failure(3, "boom");
        let mut framed = Vec::new();
        write_frame(&mut framed, &serde_json::to_vec(&resp).unwrap()).unwrap();
        let back = read_response(&mut Cursor::new(&framed)).unwrap();
        assert!(!back.ok);
        assert_eq!(back.error.as_deref(), Some("boom"));
    }
}
