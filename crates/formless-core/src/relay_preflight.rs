use anyhow::{bail, Context, Result};
use reqwest::Url;
use serde_json::Value;
use std::io::Read;
use std::time::Duration;

const HEALTH_BODY_LIMIT: u64 = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushStatus {
    Ready,
    Off,
    Misconfigured,
}

impl std::fmt::Display for PushStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Ready => "ready",
            Self::Off => "not configured",
            Self::Misconfigured => "misconfigured",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayPreflight {
    /// Use the origin we checked for both dialing and the browser pairing link.
    pub websocket_origin: String,
    pub push: PushStatus,
}

pub fn preflight_relay(base_url: &str) -> Result<RelayPreflight> {
    let mut health_url = Url::parse(base_url.trim()).context("relay URL is invalid")?;
    if !matches!(health_url.scheme(), "ws" | "wss")
        || health_url.host_str().is_none()
        || !health_url.username().is_empty()
        || health_url.password().is_some()
        || health_url.path() != "/"
        || health_url.query().is_some()
        || health_url.fragment().is_some()
    {
        bail!("relay URL must be a ws:// or wss:// origin without credentials, path, query, or fragment");
    }
    let websocket_origin = health_url.origin().ascii_serialization();
    health_url
        .set_scheme(if health_url.scheme() == "wss" {
            "https"
        } else {
            "http"
        })
        .map_err(|_| anyhow::anyhow!("relay URL cannot be used for an HTTP health check"))?;
    health_url.set_path("/health");

    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .context("could not prepare relay health check")?;
    let response = client
        .get(health_url)
        .send()
        .context("could not reach relay /health")?;
    if !response.status().is_success() {
        bail!("relay /health returned HTTP {}", response.status().as_u16());
    }
    if response
        .content_length()
        .is_some_and(|length| length > HEALTH_BODY_LIMIT)
    {
        bail!("relay /health response is too large");
    }
    let mut body = Vec::new();
    response
        .take(HEALTH_BODY_LIMIT + 1)
        .read_to_end(&mut body)
        .context("could not read relay /health response")?;
    if body.len() as u64 > HEALTH_BODY_LIMIT {
        bail!("relay /health response is too large");
    }
    let health: Value =
        serde_json::from_slice(&body).context("relay /health did not return JSON")?;
    if health.get("ok") != Some(&Value::Bool(true))
        || health.get("service").and_then(Value::as_str) != Some("formless-relay")
        || health.get("version").and_then(Value::as_u64) != Some(2)
        || health.get("mux").and_then(Value::as_u64) != Some(1)
    {
        bail!("relay /health is incompatible (requires version 2 and mux 1)");
    }
    let push = match health.get("push").and_then(Value::as_str) {
        Some("ok") => PushStatus::Ready,
        Some("off") => PushStatus::Off,
        Some("misconfigured") => PushStatus::Misconfigured,
        _ => bail!("relay /health omitted a recognized push status"),
    };
    Ok(RelayPreflight {
        websocket_origin,
        push,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn fixture(
        status: &str,
        body: &str,
        location: Option<&str>,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let status = status.to_owned();
        let body = body.to_owned();
        let location = location.map(str::to_owned);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            let size = stream.read(&mut request).unwrap();
            assert!(
                String::from_utf8_lossy(&request[..size]).starts_with("GET /health HTTP/1.1\r\n")
            );
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n{}",
                body.len(),
                location.map(|value| format!("Location: {value}\r\n")).unwrap_or_default(),
                body
            )
            .unwrap();
        });
        (format!("ws://{address}"), server)
    }

    fn health(version: u64, mux: u64, push: &str) -> String {
        format!(
            "{{\"ok\":true,\"service\":\"formless-relay\",\"version\":{version},\"mux\":{mux},\"push\":\"{push}\"}}"
        )
    }

    #[test]
    fn accepts_compatible_local_health_and_reports_push_state() {
        for (value, expected) in [
            ("ok", PushStatus::Ready),
            ("off", PushStatus::Off),
            ("misconfigured", PushStatus::Misconfigured),
        ] {
            let (base, server) = fixture("200 OK", &health(2, 1, value), None);
            assert_eq!(preflight_relay(&base).unwrap().push, expected);
            server.join().unwrap();
        }
    }

    #[test]
    fn rejects_incompatible_health_and_redirects_without_following_them() {
        for body in [
            health(1, 1, "ok"),
            health(2, 0, "ok"),
            health(2, 1, "unknown"),
        ] {
            let (base, server) = fixture("200 OK", &body, None);
            assert!(preflight_relay(&base).is_err());
            server.join().unwrap();
        }
        let (base, server) = fixture("302 Found", "{}", Some("https://invalid.example/health"));
        assert!(preflight_relay(&base).is_err());
        server.join().unwrap();
    }

    #[test]
    fn only_checks_websocket_origins() {
        for url in [
            "https://relay.example",
            "wss://user:password@relay.example",
            "wss://relay.example/path",
            "wss://relay.example/?token=secret",
            "wss://relay.example/#fragment",
        ] {
            assert!(preflight_relay(url).is_err(), "{url}");
        }
    }
}
