//! Signed delivery of new events to a loopback HTTP endpoint.

use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Map, Value, json};
use sha2::Sha256;

use crate::config::WebhookConfig;
use crate::errors::{Error, Result};

fn encode_event(config: &WebhookConfig, event: &Map<String, Value>) -> String {
    json!({
        "event_type": config.event_type,
        "event_id": event["event_id"],
        "room_id": event["room_id"],
        "fingerprint": event["fingerprint"],
        "messages": event["messages"],
        "uncertain_overlap": event["uncertain_overlap"],
        "observed_at": event["created_at"],
    })
    .to_string()
}

fn signature(body: &str, secret: &str, timestamp: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body.as_bytes());
    let digest = mac.finalize().into_bytes();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Post one event. Redirects and proxies are never followed, so the content
/// cannot leave the loopback address that the configuration was checked for.
pub fn deliver_event(
    config: &WebhookConfig,
    event: &Map<String, Value>,
    secret: &str,
) -> Result<()> {
    let body = encode_event(config, event);
    let timestamp = chrono::Utc::now().timestamp().to_string();
    let fingerprint = event["fingerprint"].as_str().unwrap_or_default();
    let request_id = format!(
        "kakao-{}-{}",
        event["event_id"],
        fingerprint.get(..12).unwrap_or(fingerprint)
    );
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs_f64(config.timeout_seconds)))
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .proxy(None)
        .user_agent(concat!("hermes-kakao-mcp/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let response = agent
        .post(&config.url)
        .header("Content-Type", "application/json; charset=utf-8")
        .header("X-Webhook-Timestamp", &timestamp)
        .header(
            "X-Webhook-Signature-V2",
            signature(&body, secret, &timestamp),
        )
        .header("X-Request-ID", request_id)
        .send(&body)
        .map_err(|_| Error::new("webhook_unreachable", "Hermes webhook is not reachable"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(Error::new(
            "webhook_http_error",
            "Hermes webhook returned a non-success status",
        )
        .with_detail("status", status.as_u16()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use super::*;

    /// Answer one request with `response` and return what was received.
    fn deliver(response: &'static str) -> (Result<()>, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut received = Vec::new();
            let mut buffer = [0; 4096];
            while !received.ends_with(b"}") {
                let count = stream.read(&mut buffer).unwrap();
                assert_ne!(count, 0, "connection closed early");
                received.extend_from_slice(&buffer[..count]);
            }
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8(received).unwrap()
        });
        let config = WebhookConfig {
            url: format!("http://127.0.0.1:{port}/webhooks/kakao?x=1"),
            secret_env: "TEST_SECRET".to_owned(),
            event_type: "kakao.message".to_owned(),
            timeout_seconds: 5.0,
        };
        let event = json!({
            "event_id": 7,
            "room_id": "self-test",
            "fingerprint": "a".repeat(64),
            "created_at": 123.0,
            "messages": [{"sender": "상대", "time": "10:00", "text": "안녕", "kind": "text"}],
            "uncertain_overlap": false,
        });
        let result = deliver_event(&config, event.as_object().unwrap(), "secret");
        (result, server.join().unwrap())
    }

    #[test]
    fn event_is_posted_with_a_valid_signature() {
        let (result, request) = deliver("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        result.unwrap();
        let (head, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("POST /webhooks/kakao?x=1 HTTP/1.1"));
        let header = |name: &str| {
            let line = head.lines().find_map(|line| {
                let (key, value) = line.split_once(": ")?;
                key.eq_ignore_ascii_case(name).then_some(value)
            });
            line.unwrap().to_owned()
        };
        assert_eq!(header("X-Request-ID"), "kakao-7-aaaaaaaaaaaa");
        assert_eq!(
            header("X-Webhook-Signature-V2"),
            signature(body, "secret", &header("X-Webhook-Timestamp"))
        );
        let decoded: Value = serde_json::from_str(body).unwrap();
        assert_eq!(decoded["messages"][0]["text"], "안녕");
        assert_eq!(decoded["observed_at"], 123.0);
    }

    #[test]
    fn errors_and_redirects_are_not_success() {
        for response in [
            "HTTP/1.1 500 Oops\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\n\r\n",
        ] {
            let (result, _) = deliver(response);
            assert_eq!(result.unwrap_err().code(), "webhook_http_error");
        }
    }

    #[test]
    fn signature_matches_the_python_edition() {
        // hmac.new(b"secret", b'1234.{"event":"hello"}', hashlib.sha256).hexdigest()
        assert_eq!(
            signature(r#"{"event":"hello"}"#, "secret", "1234"),
            "6c7e58e65d1d785a96375b580f61b96ab0ec72f2e678d2da6c15f484404e216a"
        );
    }
}
