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
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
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
