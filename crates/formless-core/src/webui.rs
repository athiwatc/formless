//! Opt-in localhost web UI (SPEC §12): the relay web app served by the
//! daemon on 127.0.0.1, speaking the protocol over a local WebSocket.
//!
//! Security: off by default; a one-time token in the URL fragment is
//! exchanged for an HttpOnly, SameSite=Strict session cookie; every request
//! must name this server in `Host` (DNS rebinding), and state-changing ones
//! must come from its own `Origin`; the same CSP as the hosted relay.

use formless_runtime::LockExt as _;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWriteExt, BufReader};

use crate::daemon::Daemon;

const INDEX: &str = include_str!("../../../relay/web/index.html");
const APP_JS: &str = include_str!("../../../relay/web/app.js");
const TRANSPORT_JS: &str = include_str!("../../../relay/web/transport.mjs");
const APP_CSS: &str = include_str!("../../../relay/web/app.css");
const MERMAID: &str = include_str!("../../../relay/web/vendor/mermaid.min.js");
// The installable app shell (SPEC §12).
const SW_JS: &str = include_str!("../../../relay/web/sw.js");
const MANIFEST: &str = include_str!("../../../relay/web/manifest.webmanifest");
const ICON_192: &[u8] = include_bytes!("../../../relay/web/icon-192.png");
const ICON_512: &[u8] = include_bytes!("../../../relay/web/icon-512.png");
const ICON_MASKABLE_192: &[u8] = include_bytes!("../../../relay/web/icon-maskable-192.png");
const ICON_MASKABLE_512: &[u8] = include_bytes!("../../../relay/web/icon-maskable-512.png");

fn web_build_id() -> &'static str {
    static BUILD_ID: OnceLock<String> = OnceLock::new();
    BUILD_ID
        .get_or_init(|| {
            let assets: [(&str, &[u8]); 11] = [
                ("/", INDEX.as_bytes()),
                ("/app.js", APP_JS.as_bytes()),
                ("/transport.mjs", TRANSPORT_JS.as_bytes()),
                ("/app.css", APP_CSS.as_bytes()),
                ("/vendor/mermaid.min.js", MERMAID.as_bytes()),
                ("/sw.js", SW_JS.as_bytes()),
                ("/manifest.webmanifest", MANIFEST.as_bytes()),
                ("/icon-192.png", ICON_192),
                ("/icon-512.png", ICON_512),
                ("/icon-maskable-192.png", ICON_MASKABLE_192),
                ("/icon-maskable-512.png", ICON_MASKABLE_512),
            ];
            let mut hasher = Sha256::new();
            for (path, bytes) in assets {
                hasher.update(path.as_bytes());
                hasher.update([0]);
                hasher.update(bytes);
                hasher.update([255]);
            }
            hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        })
        .as_str()
}

/// Same policy as the hosted relay frontend (relay/worker.js).
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
connect-src 'self' ws:; manifest-src 'self'; worker-src 'self'; base-uri 'none'; form-action 'none'; \
frame-ancestors 'none'";

const COOKIE: &str = "formless_session";

/// A running local web UI.
pub struct WebUi {
    pub port: u16,
    tokens: Mutex<HashSet<String>>,
    sessions: Mutex<HashSet<String>>,
    stop: tokio_util::sync::CancellationToken,
}

impl WebUi {
    /// A fresh one-time login URL.
    pub fn login_url(&self) -> String {
        let token = random_hex();
        self.tokens.locked().insert(token.clone());
        format!("http://127.0.0.1:{}/#local={token}", self.port)
    }

    pub fn stop(&self) {
        self.stop.cancel();
    }

    fn host_ok(&self, headers: &HeaderMap) -> bool {
        let host = headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or_default();
        host == format!("127.0.0.1:{}", self.port) || host == format!("localhost:{}", self.port)
    }

    fn origin_ok(&self, headers: &HeaderMap) -> bool {
        let origin = headers
            .get(header::ORIGIN)
            .and_then(|h| h.to_str().ok())
            .unwrap_or_default();
        origin == format!("http://127.0.0.1:{}", self.port)
            || origin == format!("http://localhost:{}", self.port)
    }

    fn session_ok(&self, headers: &HeaderMap) -> bool {
        let cookies = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|c| {
                c.trim()
                    .strip_prefix(&format!("{COOKIE}="))
                    .map(str::to_string)
            })
            .collect::<Vec<_>>();
        let sessions = self.sessions.locked();
        cookies.iter().any(|c| sessions.contains(c))
    }
}

fn random_hex() -> String {
    use rand::RngCore;
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[derive(Clone)]
struct AppState {
    paths: crate::Paths,
    ui: Arc<WebUi>,
}

/// Bind 127.0.0.1:`port` (0 = any free port) and serve until stopped or
/// the daemon shuts down.
pub async fn start(daemon: Arc<Daemon>, port: u16) -> Result<Arc<WebUi>> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| format!("bind 127.0.0.1:{port}"))?;
    let port = listener.local_addr()?.port();
    let ui = Arc::new(WebUi {
        port,
        tokens: Mutex::new(HashSet::new()),
        sessions: Mutex::new(HashSet::new()),
        stop: daemon.shutdown.child_token(),
    });
    let state = AppState {
        paths: daemon.paths.clone(),
        ui: ui.clone(),
    };
    let app = Router::new()
        .route("/", get(index))
        .route("/index.html", get(index))
        .route(
            "/app.js",
            get(|s, h, u| asset(s, h, u, "text/javascript", APP_JS)),
        )
        .route(
            "/transport.mjs",
            get(|s, h, u| asset(s, h, u, "text/javascript", TRANSPORT_JS)),
        )
        .route(
            "/app.css",
            get(|s, h, u| asset(s, h, u, "text/css", APP_CSS)),
        )
        .route("/vendor/mermaid.min.js", get(mermaid))
        .route("/sw.js", get(service_worker))
        .route(
            "/manifest.webmanifest",
            get(|s, h, u| asset(s, h, u, "application/manifest+json", MANIFEST)),
        )
        .route("/icon-192.png", get(|s, h, u| icon(s, h, u, ICON_192)))
        .route("/icon-512.png", get(|s, h, u| icon(s, h, u, ICON_512)))
        .route(
            "/icon-maskable-192.png",
            get(|s, h, u| icon(s, h, u, ICON_MASKABLE_192)),
        )
        .route(
            "/icon-maskable-512.png",
            get(|s, h, u| icon(s, h, u, ICON_MASKABLE_512)),
        )
        .route("/auth", post(auth))
        .route("/ws", get(ws))
        .with_state(state);
    let stop = ui.stop.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move { stop.cancelled().await })
            .await;
    });
    Ok(ui)
}

fn secured(status: StatusCode, content_type: &str, body: String) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, content_type.to_string()),
            (header::CONTENT_SECURITY_POLICY, CSP.to_string()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            (header::REFERRER_POLICY, "no-referrer".to_string()),
            (header::CACHE_CONTROL, "no-cache".to_string()),
            (
                header::HeaderName::from_static("x-formless-build-id"),
                web_build_id().to_string(),
            ),
        ],
        body,
    )
        .into_response()
}

fn forbidden() -> Response {
    secured(StatusCode::FORBIDDEN, "text/plain", "forbidden".into())
}

async fn index(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if !st.ui.host_ok(&headers) {
        return forbidden();
    }
    // Tells the app to talk to this daemon directly (no relay crypto).
    let page = INDEX
        .replacen(
            "<head>",
            "<head>\n<meta name=\"formless-local\" content=\"1\">",
            1,
        )
        .replace("__FORMLESS_BUILD_ID__", web_build_id());
    secured(StatusCode::OK, "text/html; charset=utf-8", page)
}

async fn asset(
    State(st): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    content_type: &'static str,
    body: &'static str,
) -> Response {
    if !st.ui.host_ok(&headers) {
        return forbidden();
    }
    if asset_version(&uri).is_some_and(|version| version != web_build_id()) {
        return secured(
            StatusCode::NOT_FOUND,
            "text/plain",
            "web asset version mismatch".into(),
        );
    }
    let body = body.replace("__FORMLESS_BUILD_ID__", web_build_id());
    let mut response = secured(StatusCode::OK, content_type, body);
    if asset_version(&uri).is_some() {
        set_immutable(&mut response);
    }
    response
}

async fn service_worker(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if !st.ui.host_ok(&headers) {
        return forbidden();
    }
    let body = SW_JS.replace("__FORMLESS_BUILD_ID__", web_build_id());
    secured(StatusCode::OK, "text/javascript", body)
}

async fn mermaid(State(st): State<AppState>, headers: HeaderMap, uri: Uri) -> Response {
    if !st.ui.host_ok(&headers) {
        return forbidden();
    }
    let version = asset_version(&uri);
    if version.is_some_and(|version| version != web_build_id()) {
        return secured(
            StatusCode::NOT_FOUND,
            "text/plain",
            "web asset version mismatch".into(),
        );
    }
    let mut response = secured(StatusCode::OK, "text/javascript", MERMAID.to_string());
    if version.is_some() {
        set_immutable(&mut response);
    }
    response
}

fn asset_version(uri: &Uri) -> Option<&str> {
    uri.query().and_then(|query| {
        query
            .split('&')
            .find_map(|parameter| parameter.strip_prefix("v="))
    })
}

fn set_immutable(response: &mut Response) {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "public, max-age=31536000, immutable".parse().unwrap(),
    );
}

async fn icon(
    State(st): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: &'static [u8],
) -> Response {
    if !st.ui.host_ok(&headers) {
        return forbidden();
    }
    if asset_version(&uri).is_some_and(|version| version != web_build_id()) {
        return secured(
            StatusCode::NOT_FOUND,
            "text/plain",
            "web asset version mismatch".into(),
        );
    }
    let mut response = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "no-cache"),
            (
                header::HeaderName::from_static("x-formless-build-id"),
                web_build_id(),
            ),
        ],
        body,
    )
        .into_response();
    if asset_version(&uri).is_some() {
        set_immutable(&mut response);
    }
    response
}

/// One-time token (from the URL fragment) for a session cookie.
async fn auth(State(st): State<AppState>, headers: HeaderMap, body: String) -> Response {
    if !st.ui.host_ok(&headers) || !st.ui.origin_ok(&headers) {
        return forbidden();
    }
    if !st.ui.tokens.locked().remove(body.trim()) {
        return secured(
            StatusCode::UNAUTHORIZED,
            "text/plain",
            "this link was already used or is invalid; run formless web again".into(),
        );
    }
    let session = random_hex();
    st.ui.sessions.locked().insert(session.clone());
    let mut res = secured(StatusCode::NO_CONTENT, "text/plain", String::new());
    if let Ok(v) = format!("{COOKIE}={session}; HttpOnly; SameSite=Strict; Path=/").parse() {
        res.headers_mut().insert(header::SET_COOKIE, v);
    }
    res
}

async fn ws(State(st): State<AppState>, headers: HeaderMap, upgrade: WebSocketUpgrade) -> Response {
    if !st.ui.host_ok(&headers) || !st.ui.origin_ok(&headers) || !st.ui.session_ok(&headers) {
        return forbidden();
    }
    let paths = st.paths.clone();
    upgrade.on_upgrade(move |socket| bridge(paths, socket))
}

/// Pump a WebSocket into an ordinary local connection to the daemon (its
/// socket or pipe): one protocol line per text frame, both ways.
async fn bridge(paths: crate::Paths, socket: WebSocket) {
    #[cfg(unix)]
    let Ok(conn) = tokio::net::UnixStream::connect(paths.socket_path()).await
    else {
        return;
    };
    #[cfg(windows)]
    let Ok(conn) = tokio::net::windows::named_pipe::ClientOptions::new().open(paths.pipe_name()) else {
        return;
    };
    let (read, mut write) = tokio::io::split(conn);
    let (mut tx, mut rx) = socket.split();
    let to_browser = async {
        // Bounded per line, like every NDJSON reader (#888).
        let mut reader = BufReader::new(read);
        while let Ok(Some(line)) =
            crate::daemon::read_frame(&mut reader, formless_protocol::MAX_FRAME_BYTES).await
        {
            if tx.send(Message::Text(line.into())).await.is_err() {
                break;
            }
        }
    };
    let from_browser = async {
        while let Some(Ok(msg)) = rx.next().await {
            match msg {
                Message::Text(t) => {
                    if write.write_all(t.as_bytes()).await.is_err()
                        || write.write_all(b"\n").await.is_err()
                    {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    };
    tokio::select! {
        _ = to_browser => {}
        _ = from_browser => {}
    }
}
