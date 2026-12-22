use std::{
    future::Future,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex, Once},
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

type Request = (String, Value);

pub fn http_server(responses: Vec<String>) -> (String, JoinHandle<Vec<Request>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();

    let handle = thread::spawn(move || {
        responses
            .into_iter()
            .map(|response| {
                let mut stream = accept(&listener);
                let timeout = Some(Duration::from_secs(5));
                stream.set_read_timeout(timeout).unwrap();
                stream.set_write_timeout(timeout).unwrap();
                let request = read_request(&stream);
                // An oversized test response can be abandoned by the client.
                let _ = stream.write_all(response.as_bytes());
                request
            })
            .collect()
    });

    (url, handle)
}

fn accept(listener: &TcpListener) -> TcpStream {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match listener.accept() {
            Ok((stream, _)) => return stream,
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
    let mut body = vec![0; length.unwrap()];
    reader.read_exact(&mut body).unwrap();
    (path, serde_json::from_slice(&body).unwrap())
}

pub fn response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}
