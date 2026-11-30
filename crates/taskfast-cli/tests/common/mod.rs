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
