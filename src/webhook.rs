//! One signed POST per connection from a local TLS reverse proxy.
use crate::{
    backend::BackendClient,
    protocol::{RelayEvent, RelayReply},
    state::unix_now,
};
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream::FuturesUnordered};
use reqwest::header::HeaderMap;
use serde_json::Value;
use std::{collections::HashMap, net::SocketAddr, sync::Mutex, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, SemaphorePermit},
    time::{Instant, sleep_until, timeout},
};
use tracing::warn;

const MAX_BODY: usize = 1024 * 1024;
const MAX_HEADERS: u64 = 16 * 1024;
const MAX_CONNECTIONS: usize = 128;
/// Acknowledged events that wait for a backend slot or run in one.
const MAX_PENDING: usize = 128;
const ACCEPT_BACKOFF: Duration = Duration::from_secs(1);
const FRESHNESS: u64 = 300;
const MAX_SEEN: usize = 16_384;

pub trait Frontend {
    type Route;
    fn verify(&self, headers: &HeaderMap, body: &[u8]) -> Option<()>;
    fn decode(&self, payload: Value) -> Option<Incoming<Self::Route>>;
    async fn send(
        &self,
        client: &reqwest::Client,
        route: Self::Route,
        event: &RelayEvent,
        replies: Vec<RelayReply>,
    ) -> Result<()>;
}

pub struct Incoming<R> {
    pub ack: Value,
    pub delivery: Option<(RelayEvent, R)>,
}

pub fn hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != 2 * N || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

pub fn timestamp<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let ts = headers.get(name)?.to_str().ok()?;
    (unix_now().abs_diff(ts.parse().ok()?) <= FRESHNESS).then_some(ts)
}

/// An acknowledged event that holds its place in the bounded queue until it is finished.
struct Accepted<'a, R> {
    event: RelayEvent,
    route: R,
    _pending: SemaphorePermit<'a>,
}

enum Claim<'a> {
    New(SemaphorePermit<'a>),
    Duplicate,
    Full,
}

pub struct Server<F> {
    address: SocketAddr,
    frontend: F,
    pub backend: BackendClient,
    client: reqwest::Client,
    slots: Semaphore,
    pending: Semaphore,
    seen: Mutex<HashMap<String, i64>>,
}

impl<F: Frontend> Server<F> {
    pub fn new(address: SocketAddr, frontend: F, backend: BackendClient) -> Result<Self> {
        ensure!(
            address.ip().is_loopback(),
            "listen must be a loopback address"
        );
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            address,
            frontend,
            slots: Semaphore::new(backend.max_concurrency()),
            pending: Semaphore::new(MAX_PENDING),
            backend,
            client,
            seen: Mutex::default(),
        })
    }

    pub async fn run(self) -> Result<&'static str> {
        let listener = TcpListener::bind(self.address)
            .await
            .context("failed to bind webhook listener")?;
        #[cfg(unix)]
        let stop = {
            use tokio::signal::unix::{SignalKind, signal};
            let mut term = signal(SignalKind::terminate())?;
            let mut interrupt = signal(SignalKind::interrupt())?;
            async move {
                tokio::select! {
                    _ = term.recv() => "SIGTERM",
                    _ = interrupt.recv() => "SIGINT",
                }
            }
        };
        #[cfg(not(unix))]
        let stop = async {
            let _ = tokio::signal::ctrl_c().await;
            "SIGINT"
        };
        tracing::info!(listen = %listener.local_addr()?, "webhook gateway started");
        Ok(self.run_until(listener, stop).await)
    }

    async fn run_until<T>(&self, listener: TcpListener, stop: impl Future<Output = T>) -> T {
        let mut connections = FuturesUnordered::new();
        let mut deliveries = FuturesUnordered::new();
        let mut accept_after = Instant::now();
        tokio::pin!(stop);
        let stopped = loop {
            let accept = async {
                sleep_until(accept_after).await;
                listener.accept().await
            };
            tokio::select! {
                stopped = &mut stop => break stopped,
                result = accept, if connections.len() < MAX_CONNECTIONS => match result {
                    Ok((stream, _)) => connections.push(self.handle(stream)),
                    Err(error) => {
                        // Errors such as descriptor exhaustion clear once other work finishes.
                        warn!(%error, "failed to accept webhook connection");
                        accept_after = Instant::now() + ACCEPT_BACKOFF;
                    }
                },
                Some(accepted) = connections.next() => {
                    deliveries.extend(accepted.map(|accepted| self.deliver(accepted)));
                }
                Some(()) = deliveries.next() => {}
            }
        };
        loop {
            tokio::select! {
                Some(accepted) = connections.next() => {
                    deliveries.extend(accepted.map(|accepted| self.deliver(accepted)));
                }
                Some(()) = deliveries.next() => {}
                else => break stopped,
            }
        }
    }

    /// Answers one request and returns its event, if any, after closing the connection.
    async fn handle(&self, mut stream: TcpStream) -> Option<Accepted<'_, F::Route>> {
        timeout(Duration::from_secs(3), self.receive(&mut stream))
            .await
            .ok()
            .flatten()
    }

    async fn deliver(&self, accepted: Accepted<'_, F::Route>) {
        let Accepted {
            event,
            route,
            _pending,
        } = accepted;
        let Ok(_permit) = self.slots.acquire().await else {
            return;
        };
        let mut replies = match self.backend.dispatch(&event).await {
            Ok(batch) => batch.messages,
            Err(error) => {
                warn!(event_id = %event.id, %error, "webhook backend dispatch failed");
                self.backend
                    .error_reply()
                    .map(|text| RelayReply {
                        text: text.into(),
                        ..Default::default()
                    })
                    .into_iter()
                    .collect()
            }
        };
        replies.retain(|r| {
            !r.text.trim().is_empty() && r.chat_id.as_ref().is_none_or(|id| *id == event.chat.id)
        });
        if let Err(error) = self
            .frontend
            .send(&self.client, route, &event, replies)
            .await
        {
            warn!(%error, "webhook reply failed");
        }
    }

    fn claim(&self, id: &str) -> Claim<'_> {
        let now = unix_now();
        let mut seen = self.seen.lock().unwrap();
        if seen.get(id).is_some_and(|until| *until >= now) {
            return Claim::Duplicate;
        }
        // Reserve a queue place before remembering the ID, so a rejected event can be retried.
        let Ok(pending) = self.pending.try_acquire() else {
            return Claim::Full;
        };
        if seen.len() >= MAX_SEEN {
            seen.retain(|_, until| *until >= now);
            if seen.len() >= MAX_SEEN {
                return Claim::Full;
            }
        }
        // A future-dated request can remain valid for twice the clock skew.
        seen.insert(id.to_owned(), now + 2 * FRESHNESS as i64);
        Claim::New(pending)
    }

    async fn receive(&self, stream: &mut TcpStream) -> Option<Accepted<'_, F::Route>> {
        let Some((headers, body)) = read_post(stream).await else {
            respond(stream, "400 Bad Request", "{}").await;
            return None;
        };
        if self.frontend.verify(&headers, &body).is_none() {
            respond(stream, "401 Unauthorized", "{}").await;
            return None;
        }
        let Some(incoming) = serde_json::from_slice(&body)
            .ok()
            .and_then(|p| self.frontend.decode(p))
        else {
            respond(stream, "400 Bad Request", "{}").await;
            return None;
        };
        let mut accepted = None;
        if let Some((event, route)) = incoming.delivery {
            match self.claim(&event.id) {
                Claim::New(pending) => {
                    accepted = Some(Accepted {
                        event,
                        route,
                        _pending: pending,
                    });
                }
                Claim::Duplicate => {}
                Claim::Full => {
                    respond(stream, "503 Service Unavailable", "{}").await;
                    return None;
                }
            }
        }
        respond(stream, "200 OK", &incoming.ack.to_string()).await;
        accepted
    }
}

async fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

// The proxy must buffer requests and supply a single Content-Length.
async fn read_post(stream: &mut TcpStream) -> Option<(HeaderMap, Vec<u8>)> {
    let mut reader = BufReader::new(stream);
    let mut head = (&mut reader).take(MAX_HEADERS);
    let mut line = String::new();
    head.read_line(&mut line).await.ok()?;
    if line != "POST / HTTP/1.1\r\n" {
        return None;
    }
    let mut headers = HeaderMap::new();
    loop {
        line.clear();
        head.read_line(&mut line).await.ok()?;
        if line == "\r\n" {
            break;
        }
        let (key, value) = line.strip_suffix("\r\n")?.split_once(':')?;
        let key = reqwest::header::HeaderName::from_bytes(key.as_bytes()).ok()?;
        if headers.insert(key, value.trim().parse().ok()?).is_some() {
            return None;
        }
    }
    if headers.contains_key("transfer-encoding") {
        return None;
    }
    let len = headers
        .get("content-length")?
        .to_str()
        .ok()?
        .parse::<usize>()
        .ok()?;
    if len > MAX_BODY {
        return None;
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body).await.ok()?;
    Some((headers, body))
}

#[cfg(test)]
mod tests;
