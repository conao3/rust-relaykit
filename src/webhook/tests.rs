use super::*;
use crate::{
    config::BackendConfig,
    discord::Discord,
    slack::Slack,
    test_support::{MockHttpServer, capture_logs, http_server, response},
};
use aws_lc_rs::{
    hmac,
    signature::{Ed25519KeyPair, KeyPair},
};
use serde_json::json;

fn fixture<F: Frontend>(frontend: F, reply: Value) -> (Server<F>, MockHttpServer) {
    let (url, backend) = http_server(vec![response("200 OK", &reply.to_string())]);
    let config = BackendConfig {
        url: Some(url),
        ..Default::default()
    };
    let server = Server::new(
        "127.0.0.1:0".parse().unwrap(),
        frontend,
        BackendClient::new(config, None).unwrap(),
    )
    .unwrap();
    (server, backend)
}

fn encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn slack_headers(body: &Value, time: i64) -> HeaderMap {
    let key = hmac::Key::new(hmac::HMAC_SHA256, b"secret");
    let tag = hmac::sign(&key, format!("v0:{time}:{body}").as_bytes());
    let mut headers = HeaderMap::new();
    headers.insert("X-Slack-Request-Timestamp", time.into());
    headers.insert(
        "X-Slack-Signature",
        format!("v0={}", encode(tag.as_ref())).parse().unwrap(),
    );
    headers
}

fn discord_headers(pair: &Ed25519KeyPair, body: &Value) -> HeaderMap {
    let time = unix_now();
    let sig = pair.sign(format!("{time}{body}").as_bytes());
    let mut headers = HeaderMap::new();
    headers.insert("X-Signature-Timestamp", time.into());
    headers.insert("X-Signature-Ed25519", encode(sig.as_ref()).parse().unwrap());
    headers
}

async fn request<F: Frontend>(
    server: &Server<F>,
    headers: HeaderMap,
    body: &Value,
    status: u16,
) -> Value {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let req = reqwest::Client::new()
        .post(format!("http://{}/", listener.local_addr().unwrap()))
        .headers(headers)
        .json(body);
    let (res, ()) = tokio::join!(req.send(), async {
        let stream = listener.accept().await.unwrap().0;
        if let Some(accepted) = server.handle(stream).await {
            server.deliver(accepted).await;
        }
    });
    let res = res.unwrap();
    assert_eq!(res.status(), status);
    res.json().await.unwrap()
}

fn event_from(backend: MockHttpServer) -> Value {
    let mut requests = backend.join().unwrap();
    assert_eq!(requests.len(), 1);
    let event = requests.pop().unwrap().1;
    let schema =
        serde_json::from_str(include_str!("../../schemas/relay-event.v1.schema.json")).unwrap();
    assert!(
        jsonschema::draft202012::new(&schema)
            .unwrap()
            .is_valid(&event)
    );
    event
}

#[tokio::test]
async fn discord_command_replies_in_thread_without_exposing_token() {
    let pair = Ed25519KeyPair::generate().unwrap();
    let (url, api) = http_server(vec![response("200 OK", "{}"); 2]);
    let discord = Discord::local_fixture(&encode(pair.public_key().as_ref()), url);
    let text = "😀".repeat(1001);
    let (server, backend) = fixture(
        discord,
        json!({"messages":[
            {"text":"blocked","chat_id":"42"},{"text":"wrong thread","thread_id":"13"},{"text":text}
        ]}),
    );
    let ping = json!({"type":1});
    assert_eq!(
        request(&server, discord_headers(&pair, &ping), &ping, 200).await,
        ping
    );
    let payload = json!({"type":2,"id":"123","application_id":"789","token":"sensitive",
        "channel_id":"12","channel":{"type":11,"parent_id":"11"},
        "member":{"user":{"id":"17","username":"dev"}},
        "data":{"name":"ask","options":[{"name":"text","value":"hello"}]}});
    request(&server, discord_headers(&pair, &ping), &payload, 401).await;
    assert_eq!(
        request(&server, discord_headers(&pair, &payload), &payload, 200).await,
        json!({"type":5})
    );
    let event = event_from(backend);
    assert!(!event.to_string().contains("sensitive"));
    assert_eq!(event["id"], "discord:123");
    assert_eq!(event["chat"]["id"], "11");
    assert_eq!(event["chat"]["thread_id"], "12");
    assert_eq!(event["sender"]["id"], "17");
    assert_eq!(event["message"]["text"], "hello");
    let sent = api.join().unwrap();
    assert_eq!(sent[0].0, "/webhooks/789/sensitive/messages/@original");
    assert_eq!(sent[1].0, "/webhooks/789/sensitive");
    let mut result = String::new();
    for (_, body) in sent {
        let chunk = body["content"].as_str().unwrap();
        assert!(chunk.encode_utf16().count() <= 2000);
        result.push_str(chunk);
        assert_eq!(body["allowed_mentions"]["parse"], json!([]));
    }
    assert_eq!(result, text);
}

fn message() -> Value {
    json!({"type":"event_callback","event_id":"Ev123","token":"legacy-secret","event":{
        "type":"message","user":"U1","channel":"C2","text":"hello","ts":"1700000001.000001","thread_ts":"1700000000.000012"
    }})
}

#[tokio::test]
async fn slack_preserves_root_retries_and_suppresses_redelivery() {
    let limited = response("429 Too Many Requests", "{}")
        .replace("Content-Length", "Retry-After: 1\r\nContent-Length");
    let (url, api) = http_server(vec![limited, response("200 OK", r#"{"ok":true}"#)]);
    let (server, backend) = fixture(
        Slack::local_fixture(url),
        json!({"messages":[{"text":"answer","reply_to_message_id":"1700000001.000001"}]}),
    );
    let payload = message();
    let start = std::time::Instant::now();
    request(&server, slack_headers(&payload, unix_now()), &payload, 200).await;
    assert!(start.elapsed() >= Duration::from_secs(1));
    // A duplicate must finish without waiting for a backend permit.
    let _permit = server.slots.acquire().await.unwrap();
    timeout(
        Duration::from_secs(2),
        request(&server, slack_headers(&payload, unix_now()), &payload, 200),
    )
    .await
    .unwrap();
    let event = event_from(backend);
    assert_eq!(event["id"], "slack:Ev123");
    assert_eq!(event["message"]["timestamp"], 1700000001);
    assert_eq!(event["message"]["id"], "1700000001.000001");
    assert_eq!(event["chat"]["thread_id"], "1700000000.000012");
    assert_eq!(event["raw"], payload["event"]);
    assert_eq!(server.seen.lock().unwrap().len(), 1);
    let sent = api.join().unwrap();
    assert_eq!(sent[0], sent[1]);
    assert_eq!(
        sent[0],
        (
            "/chat.postMessage".into(),
            json!({"channel":"C2","text":"answer","thread_ts":"1700000000.000012"})
        )
    );
}

#[tokio::test]
async fn slack_challenge_tampering_stale_requests_bots_and_edits() {
    let (server, _backend) = fixture(Slack::local_fixture(String::new()), json!({}));
    let challenge = json!({"type":"url_verification","challenge":"abc"});
    let headers = slack_headers(&challenge, unix_now());
    assert_eq!(
        request(&server, headers.clone(), &challenge, 200).await,
        json!({"challenge":"abc"})
    );
    request(&server, headers, &message(), 401).await;
    request(
        &server,
        slack_headers(&message(), unix_now() - 301),
        &message(),
        401,
    )
    .await;
    request(&server, HeaderMap::new(), &message(), 401).await;
    for (key, value) in [("bot_id", "B1"), ("subtype", "message_changed")] {
        let mut body = message();
        body["event"][key] = json!(value);
        request(&server, slack_headers(&body, unix_now()), &body, 200).await;
    }
    let mut body = message();
    body["event"]["ts"] = json!("invalid");
    request(&server, slack_headers(&body, unix_now()), &body, 400).await;
    assert!(server.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn slack_rejects_api_errors_and_invalid_retry_delays() {
    for replies in [
        vec![response("200 OK", r#"{"ok":false,"error":"sensitive"}"#)],
        vec![response("429 Too Many Requests", "sensitive")],
        vec![
            response("429 Too Many Requests", "sensitive")
                .replace("Content-Length", "Retry-After: 0\r\nContent-Length");
            3
        ],
    ] {
        let count = replies.len();
        let (url, api) = http_server(replies);
        let slack = Slack::local_fixture(url);
        let mut body = message();
        body["event"]["thread_ts"] = Value::Null;
        let (event, ()) = slack.decode(body).unwrap().delivery.unwrap();
        let reply = RelayReply {
            text: "answer".into(),
            reply_to_message_id: Some(event.message.id.clone()),
            ..Default::default()
        };
        let error = slack
            .send(&reqwest::Client::new(), (), &event, vec![reply])
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("sensitive"));
        let sent = api.join().unwrap();
        assert_eq!(sent.len(), count);
        assert_eq!(sent[0].1["thread_ts"], event.message.id);
    }
}

#[tokio::test]
async fn slack_sends_bearer_and_explicit_thread_to_web_api() {
    let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slack = Slack::local_fixture(format!("http://{}/", api.local_addr().unwrap()));
    let (event, ()) = slack.decode(message()).unwrap().delivery.unwrap();
    let reply = RelayReply {
        text: "answer".into(),
        thread_id: Some("1700000002.000003".into()),
        ..Default::default()
    };
    let client = reqwest::Client::new();
    let (sent, ()) = tokio::join!(slack.send(&client, (), &event, vec![reply]), async {
        let (mut stream, _) = api.accept().await.unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert_eq!(line, "POST /chat.postMessage HTTP/1.1\r\n");
        let mut auth = false;
        let mut len = None;
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            if name.eq_ignore_ascii_case("authorization") {
                auth = value.trim() == "Bearer test-token";
            }
            if name.eq_ignore_ascii_case("content-length") {
                len = Some(value.trim().parse().unwrap());
            }
        }
        assert!(auth);
        let mut bytes = vec![0; len.unwrap()];
        reader.read_exact(&mut bytes).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["thread_ts"], "1700000002.000003");
        respond(&mut stream, "200 OK", r#"{"ok":true}"#).await;
    });
    sent.unwrap();
}

#[tokio::test]
async fn discord_dm_with_empty_reply_clears_deferred_response() {
    let pair = Ed25519KeyPair::generate().unwrap();
    let (url, api) = http_server(vec![response("204 No Content", "")]);
    let discord = Discord::local_fixture(&encode(pair.public_key().as_ref()), url);
    let (server, backend) = fixture(discord, json!({}));
    let mut body = json!({"type":2,"id":"123","application_id":"789","token":"../unsafe",
        "channel_id":"12","channel":{"type":1},"user":{"id":"17"},"data":{"name":"hello"}});
    request(&server, discord_headers(&pair, &body), &body, 400).await;
    body["token"] = json!("abc");
    request(&server, discord_headers(&pair, &body), &body, 200).await;
    let event = event_from(backend);
    assert_eq!(event["chat"]["kind"], "dm");
    assert_eq!(event["message"]["text"], "hello");
    assert_eq!(
        api.join().unwrap(),
        [("/webhooks/789/abc/messages/@original".into(), Value::Null)]
    );
}

#[tokio::test]
async fn rejects_oversized_and_ambiguous_http_framing() {
    let (server, _backend) = fixture(Slack::local_fixture(String::new()), json!({}));
    for headers in [
        "Content-Length: 1048577",
        "Content-Length: 0\r\nContent-Length: 1",
        "Transfer-Encoding: chunked\r\nContent-Length: 0",
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut stream = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        stream
            .write_all(format!("POST / HTTP/1.1\r\n{headers}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        assert!(
            server
                .handle(listener.accept().await.unwrap().0)
                .await
                .is_none()
        );
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        assert!(reply.starts_with("HTTP/1.1 400"));
    }
}

#[tokio::test]
async fn full_queue_rejects_only_new_events_and_keeps_them_retryable() {
    let (server, backend) = fixture(Slack::local_fixture(String::new()), json!({}));
    let payload = message();
    let headers = slack_headers(&payload, unix_now());
    let queue = server.pending.acquire_many(MAX_PENDING as u32).await;
    request(&server, headers.clone(), &payload, 503).await;
    assert!(server.seen.lock().unwrap().is_empty());
    let challenge = json!({"type":"url_verification","challenge":"abc"});
    let challenge_headers = slack_headers(&challenge, unix_now());
    request(&server, challenge_headers, &challenge, 200).await;

    drop(queue);
    request(&server, headers.clone(), &payload, 200).await;
    assert_eq!(event_from(backend)["id"], "slack:Ev123");
    assert_eq!(server.pending.available_permits(), MAX_PENDING);

    // A redelivery of an accepted event needs no queue place.
    let _queue = server.pending.acquire_many(MAX_PENDING as u32).await;
    request(&server, headers, &payload, 200).await;
}

#[tokio::test]
async fn queued_events_do_not_stop_intake_and_finish_after_stop() {
    let (url, _) = http_server(Vec::new());
    let server = Server::new(
        "127.0.0.1:0".parse().unwrap(),
        Slack::local_fixture(String::new()),
        BackendClient::new(
            BackendConfig {
                url: Some(url),
                ..Default::default()
            },
            None,
        )
        .unwrap(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let client = reqwest::Client::new();
    let post = async |body: &Value| {
        let request = client.post(&url).headers(slack_headers(body, unix_now()));
        request.json(body).send().await.unwrap().status().as_u16()
    };
    let slot = server.slots.acquire().await.unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let clients = async {
        let mut body = message();
        for id in 0..MAX_PENDING {
            body["event_id"] = json!(format!("Ev{id}"));
            assert_eq!(post(&body).await, 200);
        }
        body["event_id"] = json!("EvExtra");
        assert_eq!(post(&body).await, 503);
        let challenge = json!({"type":"url_verification","challenge":"abc"});
        assert_eq!(post(&challenge).await, 200);
        assert_eq!(server.pending.available_permits(), 0);
        stop.send(()).unwrap();
        drop(slot);
    };
    let run = async { tokio::join!(server.run_until(listener, stopped), clients).0 };
    timeout(Duration::from_secs(20), run)
        .await
        .expect("webhook intake stalled")
        .unwrap();
    assert_eq!(server.pending.available_permits(), MAX_PENDING);
}

#[tokio::test]
async fn dispatch_failure_log_names_the_event_and_cause() {
    let config = BackendConfig {
        command: Some(vec!["sh".into(), "-c".into(), "exit 7".into()]),
        ..Default::default()
    };
    let server = Server::new(
        "127.0.0.1:0".parse().unwrap(),
        Slack::local_fixture(String::new()),
        BackendClient::new(config, None).unwrap(),
    )
    .unwrap();
    let payload = message();
    let headers = slack_headers(&payload, unix_now());
    let (_, logs) = capture_logs(request(&server, headers, &payload, 200)).await;
    assert!(logs.contains("webhook backend dispatch failed"), "{logs}");
    assert!(logs.contains("slack:Ev123"), "{logs}");
    assert!(logs.contains("exit status: 7"), "{logs}");
    assert!(!logs.contains("hello"), "{logs}");
}
