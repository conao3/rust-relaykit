use std::{
    future::Future,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Once,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde_json::Value;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt};

tokio::task_local! {
    static TASK_LOG_BUFFER: Arc<Mutex<Vec<u8>>>;
}

#[derive(Clone, Copy)]
struct TaskLocalWriter;

struct OptionalBufWriter(Option<Arc<Mutex<Vec<u8>>>>);

impl Write for OptionalBufWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(target) = &self.0 {
            let mut guard = target.lock().unwrap();
            for line in buf.split_inclusive(|&byte| byte == b'\n') {
                let text = String::from_utf8_lossy(line);
                if text.contains("relaykit") {
                    guard.extend_from_slice(line);
                }
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TaskLocalWriter {
    type Writer = OptionalBufWriter;

    fn make_writer(&'a self) -> Self::Writer {
        let current = TASK_LOG_BUFFER.try_with(Arc::clone).ok();
        OptionalBufWriter(current)
    }
}

fn init_test_tracing() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let subscriber = tracing_subscriber::registry()
            .with(EnvFilter::new("relaykit=debug"))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(TaskLocalWriter),
            );
        let _ = tracing::subscriber::set_global_default(subscriber);
    });
}

pub async fn capture_logs<F: Future>(future: F) -> (F::Output, String) {
    init_test_tracing();
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let output = TASK_LOG_BUFFER.scope(Arc::clone(&buffer), future).await;
    let text = String::from_utf8_lossy(&buffer.lock().unwrap()).into_owned();
    (output, text)
}

/// Directory removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "relaykit-unit-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub type Request = (String, Value);

pub struct MockHttpServer {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<Vec<Request>>>,
}

impl MockHttpServer {
    pub fn join(mut self) -> thread::Result<Vec<Request>> {
        self.handle
            .take()
            .expect("mock HTTP server handle already joined")
            .join()
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub fn http_server(responses: Vec<String>) -> (String, MockHttpServer) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        let mut collected = Vec::with_capacity(responses.len());
        for response in responses {
            let Some(mut stream) = accept(&listener, &worker_stop) else {
                break;
            };
            let timeout = Some(Duration::from_secs(5));
            stream.set_read_timeout(timeout).unwrap();
            stream.set_write_timeout(timeout).unwrap();
            let request = read_request(&stream);
            // An oversized test response can be abandoned by the client.
            let _ = stream.write_all(response.as_bytes());
            collected.push(request);
        }
        collected
    });

    (
        url,
        MockHttpServer {
            stop,
            handle: Some(handle),
        },
    )
}

fn accept(listener: &TcpListener, stop: &AtomicBool) -> Option<TcpStream> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        match listener.accept() {
            Ok((stream, _)) => return Some(stream),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for a local request"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("failed to accept local request: {error}"),
        }
    }
}

fn read_request(stream: &TcpStream) -> Request {
    let mut reader = BufReader::new(stream);
    let mut header = String::new();
    reader.read_line(&mut header).unwrap();
    let path = header.split_ascii_whitespace().nth(1).unwrap().to_owned();
    let mut length = None;
    loop {
        header.clear();
        assert_ne!(reader.read_line(&mut header).unwrap(), 0);
        if header == "\r\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse().unwrap());
        }
    }
    let length = length.unwrap_or(0);
    if length == 0 {
        return (path, Value::Null);
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let parsed = serde_json::from_slice(&body)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned()));
    (path, parsed)
}

pub fn response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_bodyless_requests_and_stops_cleanly_on_early_drop() {
        let (url, server) = http_server(vec![
            response("200 OK", r#"{"ok":true}"#),
            response("200 OK", r#"{"ok":true}"#),
        ]);
        let addr = url.strip_prefix("http://").unwrap().trim_end_matches('/');
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        assert!(reply.contains("200 OK"));

        // Dropping with an unconsumed second response must return immediately without hanging.
        let started = Instant::now();
        drop(server);
        assert!(started.elapsed() < Duration::from_millis(500));
    }
}
