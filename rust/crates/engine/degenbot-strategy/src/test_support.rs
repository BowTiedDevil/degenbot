//! Shared test fixtures for the strategy crate.

#![expect(
    clippy::expect_used,
    reason = "test fixtures fail loudly on a broken socket or lock"
)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The `params` of every request a scripted node received.
pub(crate) type RequestLog = Arc<Mutex<Vec<serde_json::Value>>>;

/// A JSON-RPC endpoint on a real unix socket. It records the `params` of every
/// request and answers through `reply(method, params)`; `Ok` is the JSON-RPC
/// `result`, `Err` is `(code, message)`.
///
/// The IPC client frames bare JSON values with no delimiter, so each buffer is
/// parsed as soon as it holds one complete value. A mock transport would prove
/// nothing where the emitted request shape is the subject.
pub(crate) fn recording_ipc_node(
    dir: &Path,
    reply: impl Fn(&str, &serde_json::Value) -> Result<serde_json::Value, (i64, String)>
        + Send
        + Sync
        + 'static,
) -> (PathBuf, RequestLog) {
    let path = dir.join("node.ipc");
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind the IPC socket");
    let log: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let reply = Arc::new(reply);
    let thread_log = Arc::clone(&log);
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let log = Arc::clone(&thread_log);
            let reply = Arc::clone(&reply);
            std::thread::spawn(move || {
                let mut pending = String::new();
                let mut chunk = [0_u8; 4096];
                loop {
                    let Ok(read) = stream.read(&mut chunk) else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    pending.push_str(&String::from_utf8_lossy(&chunk[..read]));
                    loop {
                        let Ok(request) = serde_json::from_str::<serde_json::Value>(pending.trim())
                        else {
                            break;
                        };
                        pending.clear();
                        let id = request
                            .get("id")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null);
                        let method = request
                            .get("method")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let params = request
                            .get("params")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null);
                        log.lock()
                            .expect("the recording lock is not poisoned")
                            .push(params.clone());
                        let response = match reply(&method, &params) {
                            Ok(result) => {
                                serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result})
                            }
                            Err((code, message)) => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {"code": code, "message": message},
                            }),
                        };
                        if write!(stream, "{response}").is_err() || stream.flush().is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    (path, log)
}
