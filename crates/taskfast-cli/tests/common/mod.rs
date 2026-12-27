// SPDX-License-Identifier: MIT
use std::io::{Read, Write};

#[allow(dead_code)]
pub(crate) fn stalled_502() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut tcp, _) = listener.accept().unwrap();
        let mut buf = [0u8; 8192];
        let _ = tcp.read(&mut buf);
        tcp.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 100\r\n\r\n/dummy-route-token")
            .unwrap();
        while matches!(tcp.read(&mut buf), Ok(n) if n > 0) {}
    });
    format!("http://127.0.0.1:{port}")
}

#[allow(dead_code)]
#[cfg(unix)]
pub(crate) fn private_tempdir() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    // A temp path under a group- or world-writable, non-sticky ancestor
    // (e.g. a shared /mnt scratch mount) fails the file-state tests, so vet
    // the whole ancestor chain, not just the leaf.
    fn is_private_enough(path: &Path) -> bool {
        for dir in path.ancestors() {
            let mode = match std::fs::metadata(dir) {
                Ok(meta) => meta.permissions().mode(),
                Err(_) => return false,
            };
            if mode & 0o022 != 0 && mode & 0o1000 == 0 {
                return false;
            }
        }
        true
    }

    fn private_in(base: &Path) -> Option<tempfile::TempDir> {
        let dir = tempfile::Builder::new()
            .prefix("taskfast-test")
            .tempdir_in(base)
            .ok()?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        Some(dir)
    }

    if is_private_enough(&std::env::temp_dir()) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        return dir;
    }

    if let Some(home) = std::env::var_os("HOME") {
        let base = Path::new(&home).join(".cache/taskfast-test-tmp");
        if std::fs::create_dir_all(&base).is_ok()
            && std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).is_ok()
            && is_private_enough(&base)
        {
            if let Some(dir) = private_in(&base) {
                return dir;
            }
        }
    }
    if is_private_enough(Path::new("/tmp")) {
        if let Some(dir) = private_in(Path::new("/tmp")) {
            return dir;
        }
    }
    panic!(
        "no private temp directory available; set TMPDIR to a 0700 directory whose ancestors are not group- or world-writable without the sticky bit"
    );
}

#[allow(dead_code)]
#[cfg(not(unix))]
pub(crate) fn private_tempdir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[allow(dead_code)]
pub(crate) fn dropping_server() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = seen.clone();
    std::thread::spawn(move || {
        for tcp in listener.incoming().flatten() {
            let mut tcp = tcp;
            let mut buf = [0u8; 8192];
            let _ = tcp.read(&mut buf);
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    (format!("http://127.0.0.1:{port}"), seen)
}

#[allow(dead_code)]
pub(crate) fn refused_server() -> (String, tokio::net::TcpSocket) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    (format!("http://{}", socket.local_addr().unwrap()), socket)
}

/// What a [`json_rpc_node`] was asked: the JSON-RPC method and the
/// `x-api-key` header the request carried, if any.
pub(crate) type RpcAsk = (String, Option<String>);

/// A real loopback JSON-RPC node, for the cases an in-process `MockTempoRpc`
/// cannot serve: a separate process, or an assertion about the request
/// headers. Answers each method from `results` (a raw JSON result per method)
/// and records every request it is sent.
#[allow(dead_code)]
pub(crate) fn json_rpc_node(
    results: Vec<(&'static str, String)>,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<RpcAsk>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for mut tcp in listener.incoming().flatten() {
            let (head, body) = read_request(&mut tcp);
            let api_key = head.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("x-api-key")
                    .then(|| value.trim().to_string())
            });
            let method = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["method"].as_str().map(str::to_string))
                .unwrap_or_default();
            log.lock().unwrap().push((method.clone(), api_key));
            let reply = match results.iter().find(|(m, _)| *m == method) {
                Some((_, result)) => format!(r#"{{"jsonrpc":"2.0","id":1,"result":{result}}}"#),
                None => format!(
                    r#"{{"jsonrpc":"2.0","id":1,"error":{{"code":-32601,"message":"no scripted result for {method}"}}}}"#
                ),
            };
            let _ = write!(
                tcp,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    (format!("http://127.0.0.1:{port}"), seen)
}

/// Read one HTTP request off `tcp`, honouring `Content-Length`.
fn read_request(tcp: &mut std::net::TcpStream) -> (String, String) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = tcp.read(&mut buf).unwrap_or(0);
        raw.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&raw).into_owned();
        match text.split_once("\r\n\r\n") {
            Some((head, body)) => {
                let want = content_length(head);
                if body.len() >= want || n == 0 {
                    return (head.to_string(), body.to_string());
                }
            }
            None if n == 0 => return (text, String::new()),
            None => {}
        }
    }
}

fn content_length(head: &str) -> usize {
    head.lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse().unwrap_or(0))
        })
        .unwrap_or(0)
}

#[allow(dead_code)]
pub(crate) fn lost_reply_server(
    lost_path: &'static str,
    replies: Vec<(&'static str, String)>,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let lost = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = lost.clone();
    std::thread::spawn(move || {
        for mut tcp in listener.incoming().flatten() {
            let mut raw = Vec::new();
            let mut buf = [0u8; 8192];
            let (head, body) = loop {
                let n = tcp.read(&mut buf).unwrap_or(0);
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let want = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap_or(0))
                        })
                        .unwrap_or(0usize);
                    if body.len() >= want || n == 0 {
                        break (head.to_string(), body.to_string());
                    }
                } else if n == 0 {
                    break (text, String::new());
                }
            };
            let target = head.split_whitespace().nth(1).unwrap_or("");
            if target == lost_path {
                sink.lock().unwrap().push(body);
                continue;
            }
            if let Some((_, reply)) = replies.iter().find(|(p, _)| *p == target) {
                let _ = write!(
                    tcp,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        }
    });
    (format!("http://127.0.0.1:{port}"), lost)
}
