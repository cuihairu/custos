//! Engine-side listener: accepts companion connections and dispatches
//! requests to a [`Handler`].
//!
//! Transport is `interprocess::local_socket`: real unix sockets on
//! unix-like systems, named pipes as the local equivalent on Windows. All
//! frame and dispatch logic is platform-neutral; only the socket-file
//! permission hardening and the corpse-file cleanup are unix-specific
//! (they are filesystem concepts that named pipes do not have).

use crate::{read_frame, to_local_name, write_frame, FrameError, Request, Response};
use interprocess::local_socket::{
    traits::{ListenerExt as _, Stream as _},
    Listener, ListenerOptions, Stream,
};
use serde_json::Value;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;

/// The engine's IPC method surface. Implemented by the CLI/engine wiring;
/// this crate stays engine-agnostic so tests can stub it.
pub trait Handler: Send + Sync + 'static {
    fn handle(&self, method: &str, params: &Value) -> Result<Value, String>;
}

/// A bound local socket serving one engine instance.
///
/// Bind either fails outright (bad path, permissions) or reports
/// [`BindError::AlreadyRunning`] when a live engine already owns the
/// socket; a stale socket file after a crash on unix is unlinked and
/// rebound instead (on Windows a duplicate pipe name surfaces as an io
/// error, there is no corpse file to reuse).
#[derive(Debug)]
pub struct IpcServer {
    listener: Listener,
    path: PathBuf,
}

#[derive(Debug)]
pub enum BindError {
    AlreadyRunning,
    Io(io::Error),
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BindError::AlreadyRunning => write!(f, "another engine already serves this socket"),
            BindError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl IpcServer {
    /// Bind the local socket at `path`, refusing to take over a live
    /// instance.
    pub fn bind(path: impl Into<PathBuf>) -> Result<IpcServer, BindError> {
        let path = path.into();
        if path.exists() {
            // A file is already there: either a live engine (refuse) or a
            // stale socket from a crash (safe to unlink — connect would
            // have succeeded against a live one).
            match Stream::connect(to_local_name(&path).map_err(BindError::Io)?) {
                Ok(_) => return Err(BindError::AlreadyRunning),
                Err(_) => {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        bind_with_harden(&path, harden_permissions)
    }

    /// The bound socket path (for logging and cleanup).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Accept loop on a background thread; one thread per connection
    /// because companions keep long-lived sessions open (a panel idling on
    /// its socket must not starve the tray polling the same engine).
    ///
    /// Returns the join handle so the owner can observe the accept loop's
    /// death; the socket file is removed when the listener stops (unix).
    pub fn serve_in_background(self, handler: Arc<dyn Handler>) -> JoinHandle<()> {
        let IpcServer { listener, path } = self;
        std::thread::Builder::new()
            .name("custos-ipc".into())
            .spawn(move || {
                tracing::info!(
                    target: "custos::ipc",
                    path = %path.display(),
                    "ipc listener up"
                );
                for stream in listener.incoming() {
                    match stream {
                        Ok(stream) => {
                            let handler = Arc::clone(&handler);
                            let _ = std::thread::Builder::new()
                                .name("custos-ipc-conn".into())
                                .spawn(move || serve_connection(stream, handler));
                        }
                        Err(err) => {
                            tracing::warn!(target: "custos::ipc", error = %err, "ipc accept failed");
                            break;
                        }
                    }
                }
                // Best-effort cleanup so a restart does not see our corpse
                // (unix socket files linger; named pipes vanish with the
                // last handle).
                let _ = std::fs::remove_file(&path);
            })
            .expect("spawn the ipc accept loop")
    }
}

/// Bind with an injected hardening step (the seam the tests drive). On
/// unix the socket is staged inside a private directory and only renamed
/// to its public path once it is hardened; on Windows named pipes carry
/// their own per-user default ACL, so the listener is created directly.
fn bind_with_harden(
    path: &Path,
    harden: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<IpcServer, BindError> {
    #[cfg(unix)]
    {
        bind_unix_with_harden(path, harden)
    }
    #[cfg(not(unix))]
    {
        let _ = harden;
        let name = to_local_name(path).map_err(BindError::Io)?;
        let listener = ListenerOptions::new()
            .name(name)
            .create_sync()
            .map_err(BindError::Io)?;
        Ok(IpcServer {
            listener,
            path: path.to_path_buf(),
        })
    }
}

/// Unix bind, window-free: the socket file is born with default (lax)
/// permissions, so binding straight at the public path leaves a
/// bind→harden window in which same-uid processes can connect and drive
/// the engine (audit P3-2). Staging inside a 0700 directory keeps the lax
/// socket unreachable, and the atomic rename publishes it only once it is
/// owner-only. Hardening failure is fatal (fail-closed): the caller gets
/// an error and no socket ever appears at the public path — a lax engine
/// control socket must not serve.
#[cfg(unix)]
fn bind_unix_with_harden(
    path: &Path,
    harden: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<IpcServer, BindError> {
    let staging = staging_dir(path);
    // Pid reuse after a crash can leave the old staging dir behind.
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir(&staging).map_err(BindError::Io)?;
    let staged = staging.join("s.sock");
    let outcome = (|| {
        let name = to_local_name(&staged).map_err(BindError::Io)?;
        let listener = ListenerOptions::new()
            .name(name)
            .create_sync()
            .map_err(BindError::Io)?;
        harden(&staged).map_err(BindError::Io)?;
        std::fs::rename(&staged, path).map_err(BindError::Io)?;
        Ok(IpcServer {
            listener,
            path: path.to_path_buf(),
        })
    })();
    // Cleanup in both outcomes: on success the socket was renamed out of
    // the staging dir (leaving it empty); on failure the staged socket is
    // unlinked so the listener (dropped with the local) never serves under
    // any reachable name.
    let _ = std::fs::remove_file(&staged);
    let _ = std::fs::remove_dir(&staging);
    outcome
}

/// `<parent>/.custos-ipc-bind.<pid>`: per-process staging directory that
/// holds the socket file until it is owner-only (see
/// [`bind_unix_with_harden`]).
#[cfg(unix)]
fn staging_dir(path: &Path) -> PathBuf {
    path.parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(format!(".custos-ipc-bind.{}", std::process::id()))
}

/// Restrict the socket file to its owner (0600). On a user-session
/// runtime dir the parent is already private; this closes the door for
/// system paths and /tmp fallbacks alike.
#[cfg(unix)]
fn harden_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// Windows named pipes carry their own per-user default ACL, nothing to
/// harden.
#[cfg(not(unix))]
fn harden_permissions(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Serve one client connection until it closes. Requests are handled
/// sequentially in connection order; a handler error becomes an
/// `ok:false` response (never a dropped connection) so the panel can show
/// the message instead of a disconnect.
fn serve_connection(mut stream: Stream, handler: Arc<dyn Handler>) {
    loop {
        let request = match read_frame(&mut stream) {
            Ok(bytes) => match serde_json::from_slice::<Request>(&bytes) {
                Ok(request) => request,
                Err(err) => {
                    // Undecodable frame: answer with a failure tied to no
                    // correlation id (the id was unreadable) and close, the
                    // peer is speaking a foreign protocol.
                    let resp = Response::failure(0, format!("malformed request: {err}"));
                    let bytes = serde_json::to_vec(&resp).unwrap_or_default();
                    let _ = write_frame(&mut stream, &bytes);
                    return;
                }
            },
            Err(FrameError::Closed) => return,
            Err(_) => return,
        };
        let response = match handler.handle(&request.method, &request.params) {
            Ok(result) => Response::success(request.id, result),
            Err(error) => Response::failure(request.id, error),
        };
        match serde_json::to_vec(&response) {
            Ok(bytes) => {
                if write_frame(&mut stream, &bytes).is_err() {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    struct Echo;

    impl Handler for Echo {
        fn handle(&self, method: &str, params: &Value) -> Result<Value, String> {
            match method {
                "echo" => Ok(params.clone()),
                "fail" => Err("handler exploded".into()),
                _ => Err(format!("unknown method: {method}")),
            }
        }
    }

    /// Owns the temp dir (dropped on test end, removing the socket file
    /// with it).
    struct SockGuard {
        _dir: TempDir,
    }

    fn temp_socket(tag: &str) -> (PathBuf, SockGuard) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(format!("{tag}.sock"));
        (path, SockGuard { _dir: dir })
    }

    fn wait_connected(path: &Path) -> crate::IpcClient {
        loop {
            if let Ok(c) = crate::IpcClient::connect(path) {
                return c;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn bind_refuses_a_live_instance_but_takes_a_stale_file() {
        let (path, _guard) = temp_socket("live-vs-stale");
        let server = IpcServer::bind(&path).expect("first bind");
        let _handle = server.serve_in_background(Arc::new(Echo));
        let mut client = wait_connected(&path);
        client
            .request("echo", &serde_json::json!({"x": 1}))
            .expect("live instance answers");

        match IpcServer::bind(&path) {
            Err(BindError::AlreadyRunning) => {}
            other => panic!("expected AlreadyRunning, got {other:?}"),
        }
    }

    #[test]
    fn stale_socket_file_is_replaced() {
        let (path, _guard) = temp_socket("stale");
        // A regular file nobody is listening on: connect fails, so bind
        // must clean it up rather than fail forever.
        std::fs::write(&path, b"junk").expect("plant stale file");
        let server = IpcServer::bind(&path).expect("bind over stale file");
        let _handle = server.serve_in_background(Arc::new(Echo));
        let mut client = wait_connected(&path);
        client
            .request("echo", &serde_json::json!({}))
            .expect("serving after stale cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn socket_file_permissions_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (path, _guard) = temp_socket("perms");
        let server = IpcServer::bind(&path).expect("bind");
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "socket must be owner-only");
        let _handle = server.serve_in_background(Arc::new(Echo));
    }

    #[cfg(unix)]
    #[test]
    fn bind_fails_closed_when_hardening_fails() {
        let (path, _guard) = temp_socket("fail-closed");
        // A lax engine control socket must not serve: hardening failure is
        // a bind failure (was: a warn and a wide-open listener).
        let err = bind_with_harden(&path, |_| Err(std::io::Error::other("chmod unavailable")))
            .expect_err("hardening failure must fail the bind");
        assert!(matches!(err, BindError::Io(_)), "got: {err:?}");
        assert!(!path.exists(), "no socket may remain at the public path");
        assert!(
            !staging_dir(&path).exists(),
            "staging dir left behind after failure"
        );
    }

    #[cfg(unix)]
    #[test]
    fn hardening_runs_before_the_public_path_exists() {
        let (path, _guard) = temp_socket("window");
        let public = path.clone();
        // The socket is born lax; the public name must not exist until the
        // hardening step has run (the bind→chmod window is closed by
        // staging + atomic rename, so no observer can connect early).
        let server = bind_with_harden(&path, move |staged| {
            assert!(staged.exists(), "harden must see the staged socket");
            assert!(
                !public.exists(),
                "public path must not exist while the socket is still lax"
            );
            Ok(())
        })
        .expect("bind with spied harden");
        let _handle = server.serve_in_background(Arc::new(Echo));
    }

    #[cfg(unix)]
    #[test]
    fn bind_leaves_no_staging_directory_behind() {
        let (path, _guard) = temp_socket("staging-cleanup");
        let server = IpcServer::bind(&path).expect("bind");
        let parent = path.parent().expect("parent");
        let leftovers: Vec<String> = std::fs::read_dir(parent)
            .expect("read parent")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".custos-ipc-bind"))
            .collect();
        assert!(leftovers.is_empty(), "staging leftovers: {leftovers:?}");
        let _handle = server.serve_in_background(Arc::new(Echo));
    }

    #[test]
    fn handler_errors_become_failure_responses_not_drops() {
        let (path, _guard) = temp_socket("errors");
        let server = IpcServer::bind(&path).expect("bind");
        let _handle = server.serve_in_background(Arc::new(Echo));
        let mut client = wait_connected(&path);

        let err = client.request("fail", &serde_json::json!({})).unwrap_err();
        assert!(err.to_string().contains("handler exploded"));
        // The same connection still works afterwards.
        let v = client
            .request("echo", &serde_json::json!({"ok": true}))
            .expect("connection survives an error response");
        assert_eq!(v, serde_json::json!({"ok": true}));
        let err2 = client.request("nope", &serde_json::json!({})).unwrap_err();
        assert!(err2.to_string().contains("unknown method: nope"));
    }

    #[test]
    fn concurrent_clients_are_served_interleaved() {
        let (path, _guard) = temp_socket("concurrent");
        let server = IpcServer::bind(&path).expect("bind");
        let _handle = server.serve_in_background(Arc::new(Echo));
        let path_arc = std::sync::Arc::new(path);

        let mut joins = Vec::new();
        for n in 0..4u64 {
            let path = std::sync::Arc::clone(&path_arc);
            joins.push(std::thread::spawn(move || {
                let mut client = loop {
                    if let Ok(c) = crate::IpcClient::connect(&*path) {
                        break c;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                };
                // Long-lived session with sequential requests: proves the
                // per-connection thread keeps other clients unblocked.
                for step in 0..5u64 {
                    let v = client
                        .request("echo", &serde_json::json!({"n": n, "step": step}))
                        .expect("request succeeds");
                    assert_eq!(v, serde_json::json!({"n": n, "step": step}));
                }
            }));
        }
        for join in joins {
            join.join().expect("client thread");
        }
    }
}
