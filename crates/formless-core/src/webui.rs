//! Opt-in localhost web UI (SPEC §12): the relay web app served by the
//! daemon on 127.0.0.1, speaking the protocol over a local WebSocket.
//!
//! Security: off by default; a one-time token in the URL fragment is
//! exchanged for a session credential the browser offers explicitly on its
//! same-origin WebSocket. No cookies. Host and Origin checks still apply.

use formless_runtime::LockExt as _;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};
use axum::extract::ws::{close_code, CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

use crate::daemon::Daemon;

const INDEX: &str = include_str!("../../../relay/web/index.html");
const APP_JS: &str = include_str!("../../../relay/web/app.js");
const LOCALE_POLICY_JS: &str = include_str!("../../../relay/web/locale-policy.js");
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
                ("/locale-policy.js", LOCALE_POLICY_JS.as_bytes()),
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
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; \
media-src blob:; connect-src 'self' ws:; manifest-src 'self'; worker-src 'self'; base-uri 'none'; form-action 'none'; \
frame-ancestors 'none'";

const LOCAL_PROTOCOL: &str = "formless-local-v1";
const AUTH_PROTOCOL_PREFIX: &str = "auth.";
const MAX_LOGIN_LINKS: usize = 64;
const MAX_SESSIONS: usize = 128;

#[derive(Default)]
struct LocalAuth {
    links: VecDeque<String>,
    sessions: VecDeque<LocalSession>,
}

struct LocalSession {
    credential: String,
    origin: String,
    invalidated: CancellationToken,
}

impl Drop for LocalSession {
    fn drop(&mut self) {
        self.invalidated.cancel();
    }
}

impl LocalAuth {
    fn add_link(&mut self, token: String) {
        if self.links.len() == MAX_LOGIN_LINKS {
            self.links.pop_front();
        }
        self.links.push_back(token);
    }

    fn use_link(&mut self, token: &str) -> bool {
        self.links
            .iter()
            .position(|link| link == token)
            .and_then(|index| self.links.remove(index))
            .is_some()
    }

    fn add_session(&mut self, credential: String, origin: String, stop: &CancellationToken) {
        if self.sessions.len() == MAX_SESSIONS {
            self.sessions.pop_front();
        }
        self.sessions.push_back(LocalSession {
            credential,
            origin,
            invalidated: stop.child_token(),
        });
    }

    fn session(&self, credential: &str, origin: &str) -> Option<CancellationToken> {
        let session = self.sessions.iter().find(|session| {
            session.origin == origin
                && session.credential == credential
                && !session.invalidated.is_cancelled()
        })?;
        Some(session.invalidated.clone())
    }
}

/// A running local web UI.
pub struct WebUi {
    pub port: u16,
    auth: Mutex<LocalAuth>,
    stop: CancellationToken,
}

impl WebUi {
    /// A fresh one-time login URL.
    pub fn login_url(&self) -> String {
        let token = random_hex();
        self.auth.locked().add_link(token.clone());
        format!("http://127.0.0.1:{}/#local={token}", self.port)
    }

    pub fn stop(&self) {
        self.stop.cancel();
    }

    fn allowed_host<'a>(&self, headers: &'a HeaderMap) -> Option<&'a str> {
        let host = headers.get(header::HOST)?.to_str().ok()?;
        (host == format!("127.0.0.1:{}", self.port) || host == format!("localhost:{}", self.port))
            .then_some(host)
    }

    fn same_origin<'a>(&self, headers: &'a HeaderMap) -> Option<&'a str> {
        let host = self.allowed_host(headers)?;
        let origin = headers.get(header::ORIGIN)?.to_str().ok()?;
        (origin.strip_prefix("http://") == Some(host)).then_some(origin)
    }

    fn websocket_session(&self, headers: &HeaderMap) -> Option<CancellationToken> {
        self.auth
            .locked()
            .session(offered_credential(headers)?, self.same_origin(headers)?)
    }
}

fn offered_credential(headers: &HeaderMap) -> Option<&str> {
    let offered = headers.get(header::SEC_WEBSOCKET_PROTOCOL)?.to_str().ok()?;
    let (protocol, credential) = offered.split_once(',')?;
    if protocol.trim() != LOCAL_PROTOCOL {
        return None;
    }
    credential.trim().strip_prefix(AUTH_PROTOCOL_PREFIX)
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
        auth: Mutex::new(LocalAuth::default()),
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
            "/locale-policy.js",
            get(|s, h, u| asset(s, h, u, "text/javascript", LOCALE_POLICY_JS)),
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
        .route("/auth", post(auth).layer(DefaultBodyLimit::max(128)))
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
    if st.ui.allowed_host(&headers).is_none() {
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
    if st.ui.allowed_host(&headers).is_none() {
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
    if st.ui.allowed_host(&headers).is_none() {
        return forbidden();
    }
    let body = SW_JS.replace("__FORMLESS_BUILD_ID__", web_build_id());
    secured(StatusCode::OK, "text/javascript", body)
}

async fn mermaid(State(st): State<AppState>, headers: HeaderMap, uri: Uri) -> Response {
    if st.ui.allowed_host(&headers).is_none() {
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
    if st.ui.allowed_host(&headers).is_none() {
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

/// Exchange a one-time fragment token for an origin-bound credential.
async fn auth(State(st): State<AppState>, headers: HeaderMap, body: String) -> Response {
    let Some(origin) = st.ui.same_origin(&headers) else {
        return forbidden();
    };
    let mut auth = st.ui.auth.locked();
    if st.ui.stop.is_cancelled() || !auth.use_link(body.trim()) {
        return secured(
            StatusCode::UNAUTHORIZED,
            "text/plain",
            "this link was already used or is invalid; run formless web again".into(),
        );
    }
    let credential = random_hex();
    auth.add_session(credential.clone(), origin.to_owned(), &st.ui.stop);
    let mut response = secured(StatusCode::OK, "text/plain", credential);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

async fn ws(State(st): State<AppState>, headers: HeaderMap, upgrade: WebSocketUpgrade) -> Response {
    let Some(session) = st.ui.websocket_session(&headers) else {
        return forbidden();
    };
    // Negotiate only the public protocol name; do not echo the credential.
    upgrade
        .protocols([LOCAL_PROTOCOL])
        .on_upgrade(move |mut socket| async move {
            let (code, reason) = tokio::select! {
                biased;
                _ = st.ui.stop.cancelled() => (close_code::AWAY, "local listener stopped"),
                _ = session.cancelled() => (close_code::POLICY, "local sign-in ended"),
                _ = bridge(st.paths, &mut socket) => return,
            };
            let close = Message::Close(Some(CloseFrame {
                code,
                reason: reason.into(),
            }));
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(1), socket.send(close)).await;
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ui(port: u16) -> WebUi {
        WebUi {
            port,
            auth: Mutex::new(LocalAuth::default()),
            stop: CancellationToken::new(),
        }
    }

    fn headers(host: &'static str, origin: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, header::HeaderValue::from_static(host));
        headers.insert(header::ORIGIN, header::HeaderValue::from_static(origin));
        headers
    }

    #[tokio::test]
    async fn one_time_exchange_returns_an_uncacheable_non_cookie_response() {
        let web = Arc::new(ui(4811));
        web.auth.locked().add_link("fixture-link".into());
        let response = auth(
            State(AppState {
                paths: crate::Paths {
                    data_dir: Default::default(),
                    config_dir: Default::default(),
                    profile: "fixture".into(),
                },
                ui: web.clone(),
            }),
            headers("127.0.0.1:4811", "http://127.0.0.1:4811"),
            "fixture-link".into(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        let state = web.auth.locked();
        assert!(state.links.is_empty());
        assert_eq!(state.sessions.len(), 1);
    }

    #[test]
    fn websocket_session_requires_a_matching_origin_and_explicit_protocol() {
        let web = ui(4812);
        let origin = "http://127.0.0.1:4812";
        web.auth
            .locked()
            .add_session("fixture-only".into(), origin.into(), &web.stop);
        let mut own = headers("127.0.0.1:4812", origin);
        assert!(web.websocket_session(&own).is_none());
        own.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            header::HeaderValue::from_static("formless-local-v1, auth.fixture-only"),
        );
        assert!(web.websocket_session(&own).is_some());

        let aliased = headers("localhost:4812", origin);
        assert!(web.same_origin(&aliased).is_none());
        let other_port = headers("127.0.0.1:4812", "http://127.0.0.1:4813");
        assert!(web.same_origin(&other_port).is_none());
        let localhost = headers("localhost:4812", "http://localhost:4812");
        assert!(web.same_origin(&localhost).is_some());
        assert!(web
            .auth
            .locked()
            .session("fixture-only", "http://localhost:4812")
            .is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn websocket_negotiates_only_the_public_protocol_and_bridges_to_a_fixture() {
        use tokio::io::AsyncBufReadExt;
        use tokio::time::{timeout, Duration};
        use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as ClientMessage};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let web = Arc::new(ui(addr.port()));
        web.auth
            .locked()
            .add_session("fixture-only".into(), origin.clone(), &web.stop);
        let base = std::path::Path::new("/tmp").join(format!("fl-web-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&base).unwrap();
        let paths = crate::Paths {
            data_dir: base.clone(),
            config_dir: base.clone(),
            profile: "fixture".into(),
        };
        let ipc = tokio::net::UnixListener::bind(paths.socket_path()).unwrap();
        let server = tokio::spawn(async move {
            let (conn, _) = ipc.accept().await.unwrap();
            let mut conn = BufReader::new(conn);
            let mut line = String::new();
            conn.read_line(&mut line).await.unwrap();
            assert_eq!(line, "{\"fixture\":\"request\"}\n");
            conn.write_all(b"{\"fixture\":\"reply\"}\n").await.unwrap();
            line.clear();
            assert_eq!(conn.read_line(&mut line).await.unwrap(), 0);
        });
        let app = Router::new().route("/ws", get(ws)).with_state(AppState {
            paths,
            ui: web.clone(),
        });
        let http = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut request = format!("ws://{addr}/ws").into_client_request().unwrap();
        request
            .headers_mut()
            .insert(header::ORIGIN, origin.parse().unwrap());
        request.headers_mut().insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            header::HeaderValue::from_static("formless-local-v1, auth.fixture-only"),
        );
        timeout(Duration::from_secs(5), async {
            let (mut socket, response) = tokio_tungstenite::connect_async(request).await.unwrap();
            assert!(response.headers()[header::SEC_WEBSOCKET_PROTOCOL] == LOCAL_PROTOCOL);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
            socket
                .send(ClientMessage::Text("{\"fixture\":\"request\"}".to_owned()))
                .await
                .unwrap();
            let reply = socket.next().await.unwrap().unwrap();
            assert_eq!(
                reply.to_text().unwrap().trim_end(),
                "{\"fixture\":\"reply\"}"
            );
            web.stop();
            assert!(
                matches!(socket.next().await, Some(Ok(ClientMessage::Close(Some(frame))))
                if u16::from(frame.code) == close_code::AWAY)
            );
            server.await.unwrap();
        })
        .await
        .unwrap();
        http.abort();
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn auth_state_is_bounded_and_invalidates_live_sessions() {
        let web = ui(4814);
        let origin = "http://127.0.0.1:4814";
        let mut auth = web.auth.locked();
        for n in 0..=MAX_LOGIN_LINKS {
            auth.add_link(format!("fixture-link-{n}"));
        }
        assert_eq!(auth.links.len(), MAX_LOGIN_LINKS);
        assert!(!auth.links.iter().any(|link| link == "fixture-link-0"));
        assert!(auth.use_link("fixture-link-1"));
        assert_eq!(auth.links.len(), MAX_LOGIN_LINKS - 1);

        auth.add_session("fixture-oldest".into(), origin.into(), &web.stop);
        let oldest = auth.session("fixture-oldest", origin).unwrap();
        for n in 0..MAX_SESSIONS {
            auth.add_session(format!("fixture-session-{n}"), origin.into(), &web.stop);
        }
        assert_eq!(auth.sessions.len(), MAX_SESSIONS);
        assert!(oldest.is_cancelled());
        let active = auth.session("fixture-session-0", origin).unwrap();
        assert!(!active.is_cancelled());
        web.stop();
        assert!(active.is_cancelled());
    }
}

/// Pump a WebSocket into an ordinary local connection to the daemon (its
/// socket or pipe): one protocol line per text frame, both ways.
async fn bridge(paths: crate::Paths, socket: &mut WebSocket) {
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
