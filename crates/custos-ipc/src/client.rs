//! Companion-side client: connect to the engine socket and exchange
//! framed requests/responses over one long-lived connection.

use crate::{
    read_response, to_local_name, write_request, CorrelationId, FrameError, Request, Response,
};
use interprocess::local_socket::{traits::Stream as _, Stream};
use serde_json::Value;
use std::io;
use std::path::Path;
use std::time::Duration;

/// Errors a client can hit, from connection refusal (engine down — the
/// panel maps this to the "service not running" badge) to protocol
/// mismatches (bumped framing, foreign peer).
#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("cannot reach the engine at {path}: {source}")]
    Connect {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("response id {got} does not match request id {expected}")]
    MismatchedId {
        got: CorrelationId,
        expected: CorrelationId,
    },
    #[error("engine reported: {0}")]
    Engine(String),
}

/// One connection to the engine. Requests are sequential on the wire
/// (send, read the matching response); callers that need overlap open a
/// second connection, mirroring the server's per-connection threads.
#[derive(Debug)]
pub struct IpcClient {
    stream: Stream,
    next_id: CorrelationId,
}

impl IpcClient {
    /// Connect to the socket at `path` with the default 5 s I/O timeout.
    pub fn connect(path: impl AsRef<Path>) -> Result<IpcClient, IpcError> {
        Self::connect_with_timeout(path, Duration::from_secs(5))
    }

    pub fn connect_with_timeout(
        path: impl AsRef<Path>,
        timeout: Duration,
    ) -> Result<IpcClient, IpcError> {
        let path = path.as_ref();
        // Name conversion failing is the same surface as a refused
        // connection for callers: the engine is unreachable.
        let name = to_local_name(path).map_err(|source| IpcError::Connect {
            path: path.display().to_string(),
            source,
        })?;
        let stream = Stream::connect(name).map_err(|source| IpcError::Connect {
            path: path.display().to_string(),
            source,
        })?;
        // A hung engine must not freeze a companion forever; the panel and
        // tray treat a timeout like a disconnect (badge goes gray).
        let _ = stream.set_recv_timeout(Some(timeout));
        let _ = stream.set_send_timeout(Some(timeout));
        Ok(IpcClient { stream, next_id: 1 })
    }

    /// Send one request and await its response. An `ok:false` answer is
    /// returned as [`IpcError::Engine`] (the transport is healthy, the
    /// engine refused the operation).
    pub fn request(&mut self, method: &str, params: &Value) -> Result<Value, IpcError> {
        let id = self.next_id;
        self.next_id += 1;
        let request = Request {
            id,
            method: method.to_owned(),
            params: params.clone(),
        };
        write_request(&mut self.stream, &request)?;
        let response = read_response(&mut self.stream)?;
        Self::succeed(id, response)
    }

    fn succeed(id: CorrelationId, response: Response) -> Result<Value, IpcError> {
        if response.id != id {
            return Err(IpcError::MismatchedId {
                got: response.id,
                expected: id,
            });
        }
        if response.ok {
            Ok(response.result.unwrap_or(Value::Null))
        } else {
            Err(IpcError::Engine(
                response
                    .error
                    .unwrap_or_else(|| "unknown engine error".into()),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn connect_refusal_names_the_engine_path() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("missing.sock");
        match IpcClient::connect(&path) {
            Err(IpcError::Connect { path: p, .. }) => {
                assert_eq!(p, path.display().to_string());
            }
            other => panic!("expected Connect error, got {other:?}"),
        }
    }

    #[test]
    fn mismatched_response_id_is_a_protocol_error() {
        let bad = Response {
            id: 99,
            ok: true,
            result: Some(Value::Null),
            error: None,
        };
        match IpcClient::succeed(1, bad) {
            Err(IpcError::MismatchedId { got, expected }) => {
                assert_eq!((got, expected), (99, 1));
            }
            other => panic!("expected MismatchedId, got {other:?}"),
        }
    }
}
