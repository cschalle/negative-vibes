//! Local scripted server shared by the client and the GTK workflow test.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

pub const ME: &str = r#"{"id":"user-1","email":"a@example.net"}"#;
pub const ALBUM: &str = r#"{"id":"album-1","albumName":"Estiu"}"#;
pub const ASSET: &str = r#"{"id":"photo-1","status":"created"}"#;

pub fn server(script: Vec<(u16, &'static str)>) -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let root = format!("http://{}/photos", listener.local_addr().unwrap());
    let thread = thread::spawn(move || {
        let mut received = Vec::new();
        listener.set_nonblocking(true).unwrap();
        for (status, reply) in script {
            let start = std::time::Instant::now();
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && start.elapsed() < Duration::from_secs(12) => thread::sleep(Duration::from_millis(5)),
                    Err(e) => panic!("mock Immich request {}: {e}", received.len() + 1),
                }
            };
            socket.set_nonblocking(false).unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(&socket);
            let mut request = String::new();
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if let Some(size) = line.to_lowercase().strip_prefix("content-length:") {
                    length = size.trim().parse().unwrap();
                }
                request.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            request.push_str(&String::from_utf8_lossy(&body));
            received.push(request);
            write!(
                socket,
                "HTTP/1.1 {status} Test\r\nConnection: close\r\nContent-Type: application/json\r\nLocation: /wrong-place\r\nContent-Length: {}\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        }
        received
    });
    (root, thread)
}
