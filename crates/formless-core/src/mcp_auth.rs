//! OAuth 2.1 for remote MCP servers (SPEC §7.9, MCP authorization):
//! protected-resource metadata → authorization-server metadata → dynamic
//! client registration (when offered) → authorization code + PKCE on a
//! loopback callback, with the `resource` indicator. Tokens are stored per
//! server like the provider's (keychain + `0600` file), refreshed with
//! rotation, and never shown to the model or Tools.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

use crate::auth::{
    delete_named_secret, load_named_secret, now_epoch, refresh_tokens, run_code_flow,
    save_named_secret, OAuthTokens,
};
use crate::config::{AuthCfg, McpServerCfg};
use crate::Paths;
use std::time::Duration;

const MCP_REFRESH_LOCK_WAIT: Duration = Duration::from_secs(30);
const MCP_LOGOUT_LOCK_WAIT: Duration = Duration::from_secs(35);

async fn acquire_server_lock(paths: &Paths, server: &str, wait: Duration) -> Result<std::fs::File> {
    tokio::time::timeout(
        wait,
        crate::auth::refresh_file_lock(paths, &format!("mcp-{server}")),
    )
    .await
    .map_err(|_| {
        anyhow!(
            "timed out waiting for MCP OAuth lock for '{server}' after {}s",
            wait.as_secs()
        )
    })?
}

fn secret_name(server: &str) -> String {
    format!("mcp-oauth-{server}")
}

pub(crate) fn server_name_is_safe(server: &str) -> bool {
    !server.is_empty()
        && !server
            .chars()
            .any(|character| character.is_control() || "/\\:*?\"<>|".contains(character))
}

/// What a login stores: the tokens plus what refreshing, revoking and
/// logging in again need, and which server address it is for (#866).
fn record(tokens: &OAuthTokens, auth: &AuthCfg, about: &LoginAbout) -> Value {
    json!({
        "tokens": tokens,
        "client_id": auth.client_id,
        "token_url": auth.token_url,
        "resource": auth.extra_token_params.get("resource"),
        "server_url": about.server_url,
        "revocation_url": about.revocation_url,
        "redirect_port": about.redirect_port,
    })
}

/// Facts about a login kept beside its tokens.
#[derive(Default, Clone)]
struct LoginAbout {
    server_url: String,
    revocation_url: Option<String>,
    redirect_port: Option<u16>,
}

fn about_from_record(rec: &Value) -> LoginAbout {
    LoginAbout {
        server_url: rec["server_url"].as_str().unwrap_or_default().to_string(),
        revocation_url: rec["revocation_url"].as_str().map(str::to_string),
        redirect_port: rec["redirect_port"]
            .as_u64()
            .and_then(|p| u16::try_from(p).ok()),
    }
}

fn auth_from_record(rec: &Value) -> AuthCfg {
    let mut auth = AuthCfg {
        mode: "oauth".into(),
        client_id: rec["client_id"].as_str().unwrap_or_default().into(),
        token_url: rec["token_url"].as_str().unwrap_or_default().into(),
        ..Default::default()
    };
    if let Some(r) = rec["resource"].as_str() {
        auth.extra_token_params.insert("resource".into(), r.into());
    }
    auth
}

/// Whether a server has stored OAuth credentials.
pub fn has_login(paths: &Paths, server: &str) -> bool {
    load_named_secret(paths, &secret_name(server)).is_some()
}

/// Compare every recorded audience binding. Older records may have only
/// the resource or the server URL; an entirely unbound record needs login.
fn record_matches_server(record: &Value, server_url: &str) -> bool {
    let Ok(expected) = reqwest::Url::parse(server_url) else {
        return false;
    };
    if !matches!(expected.scheme(), "http" | "https") || expected.fragment().is_some() {
        return false;
    }
    let mut bound = false;
    for field in ["server_url", "resource"] {
        match &record[field] {
            Value::Null => continue,
            Value::String(url) if url.is_empty() => continue,
            Value::String(url) if reqwest::Url::parse(url).ok().as_ref() == Some(&expected) => {
                bound = true
            }
            _ => return false,
        }
    }
    bound
}

/// None means no saved login; false means a saved login has a stale audience.
pub(crate) fn login_binding(paths: &Paths, server: &str, server_url: &str) -> Option<bool> {
    stored_login_record(paths, server).map(|record| record_matches_server(&record, server_url))
}

pub(crate) fn stored_login_record(paths: &Paths, server: &str) -> Option<Value> {
    load_named_secret(paths, &secret_name(server))
}

pub(crate) fn save_login_record(paths: &Paths, server: &str, record: &Value) -> Result<()> {
    save_named_secret(paths, &secret_name(server), record)
}

pub(crate) fn delete_login_record(paths: &Paths, server: &str) -> Vec<String> {
    delete_named_secret(paths, &secret_name(server))
}

/// Synchronous logout for callers outside Tokio.
pub fn logout(paths: &Paths, server: &str) -> Result<Vec<String>> {
    if tokio::runtime::Handle::try_current().is_ok() {
        bail!("use logout_async from within a Tokio runtime");
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(logout_inner(paths, server, true))
}

/// Log out without blocking a Tokio worker. The per-server lock coordinates
/// deletion with any in-flight refresh in this or another process.
pub async fn logout_async(paths: &Paths, server: &str) -> Result<Vec<String>> {
    logout_inner(paths, server, false).await
}

async fn logout_inner(paths: &Paths, server: &str, revoke: bool) -> Result<Vec<String>> {
    let lock = acquire_server_lock(paths, server, MCP_LOGOUT_LOCK_WAIT).await?;
    let paths = paths.clone();
    let server = server.to_string();
    let delete_server = server.clone();
    let (mut out, revocation) =
        tokio::task::spawn_blocking(move || delete_login_under_lock(&paths, &delete_server, lock))
            .await
            .context("MCP OAuth logout task failed")??;

    if let Some((url, client_id, token, hint)) = revocation {
        if revoke {
            out.push(
                match crate::auth::revoke_token(&url, &client_id, &token, hint).await {
                    Ok(()) => {
                        format!("Revoked the login for '{server}' at its authorization server.")
                    }
                    Err(e) => format!(
                        "Could not revoke the login for '{server}' ({e:#}); local copies deleted."
                    ),
                },
            );
        } else {
            out.push(format!(
                "Could not revoke the login for '{server}' (revocation skipped inside the daemon runtime); local copies deleted."
            ));
        }
    }
    Ok(out)
}

fn delete_login_under_lock(
    paths: &Paths,
    server: &str,
    _lock: std::fs::File,
) -> Result<(Vec<String>, Option<(String, String, String, &'static str)>)> {
    let mut out = Vec::new();
    let mut revocation = None;
    if let Some(rec) = load_named_secret(paths, &secret_name(server)) {
        let about = about_from_record(&rec);
        let tokens: Option<OAuthTokens> = serde_json::from_value(rec["tokens"].clone()).ok();
        match (about.revocation_url.as_deref(), tokens) {
            (Some(url), Some(t)) => {
                let (token, hint) = match t.refresh_token.as_deref().filter(|r| !r.is_empty()) {
                    Some(r) => (r.to_string(), "refresh_token"),
                    None => (t.access_token.clone(), "access_token"),
                };
                let client_id = rec["client_id"].as_str().unwrap_or_default().to_string();
                revocation = Some((url.to_string(), client_id, token, hint));
            }
            _ => out.push(format!(
                "'{server}' named no revocation endpoint: only the local copies were deleted."
            )),
        }
    }
    let left = delete_named_secret(paths, &secret_name(server));
    if !left.is_empty() {
        bail!(
            "could not delete MCP OAuth credentials for '{server}': {}",
            left.join(", ")
        );
    }
    Ok((out, revocation))
}

/// A current access token for the server at `server_url`, refreshed (and
/// the rotated refresh token stored) when it has expired. None when not
/// logged in. A login made for another address is refused, so a server
/// re-added under an old name never gets another server's token (#866).
pub async fn bearer(paths: &Paths, server: &str, server_url: &str) -> Result<Option<String>> {
    let Some(rec) = load_named_secret(paths, &secret_name(server)) else {
        return Ok(None);
    };
    if !record_matches_server(&rec, server_url) {
        return Ok(None);
    }
    let tokens: OAuthTokens = serde_json::from_value(rec["tokens"].clone())?;
    if !tokens.is_expired(now_epoch()) {
        return Ok(Some(tokens.access_token));
    }
    refresh_observed(paths, server, Some(tokens.access_token), Some(server_url))
        .await
        .map(Some)
}

/// Refresh the stored tokens now (e.g. after a 401). Serialised per server
/// across processes; a token another caller already replaced is used as is
/// (#865). The detached worker is bounded by the lock wait and token HTTP
/// timeouts so request cancellation cannot strand it indefinitely.
pub async fn refresh(paths: &Paths, server: &str) -> Result<String> {
    let observed = load_named_secret(paths, &secret_name(server))
        .and_then(|record| record["tokens"]["access_token"].as_str().map(str::to_owned));
    refresh_observed(paths, server, observed, None).await
}

pub(crate) async fn refresh_observed(
    paths: &Paths,
    server: &str,
    observed: Option<String>,
    server_url: Option<&str>,
) -> Result<String> {
    let paths = paths.clone();
    let server = server.to_owned();
    let server_url = server_url.map(str::to_owned);
    tokio::spawn(async move { refresh_inner(&paths, &server, observed, server_url).await })
        .await
        .context("MCP OAuth refresh task failed")?
}

async fn refresh_inner(
    paths: &Paths,
    server: &str,
    observed: Option<String>,
    server_url: Option<String>,
) -> Result<String> {
    let _file = acquire_server_lock(paths, server, MCP_REFRESH_LOCK_WAIT).await?;
    let rec = load_named_secret(paths, &secret_name(server)).with_context(|| {
        format!("MCP server '{server}' needs authorization: run `formless mcp login {server}`")
    })?;
    let tokens: OAuthTokens = serde_json::from_value(rec["tokens"].clone())?;
    if server_url
        .as_ref()
        .is_some_and(|url| !record_matches_server(&rec, url))
    {
        bail!("MCP login audience changed: run `formless mcp login {server}`");
    }
    if observed.as_deref() != Some(tokens.access_token.as_str()) && !tokens.is_expired(now_epoch())
    {
        return Ok(tokens.access_token);
    }
    let auth = auth_from_record(&rec);
    let fresh = refresh_tokens(&auth, &tokens).await.with_context(|| {
        format!("refresh MCP login for '{server}' (run `formless mcp login {server}` again)")
    })?;
    save_named_secret(
        paths,
        &secret_name(server),
        &record(&fresh, &auth, &about_from_record(&rec)),
    )?;
    Ok(fresh.access_token)
}

/// `WWW-Authenticate: Bearer resource_metadata="…"` → that URL.
fn resource_metadata_hint(header: &str) -> Option<String> {
    let at = header.find("resource_metadata=")? + "resource_metadata=".len();
    let rest = header[at..].trim_start_matches('"');
    Some(rest.split(['"', ',']).next()?.trim().to_string())
}

fn get_json(client: &reqwest::blocking::Client, url: &str) -> Result<Value> {
    let resp = client
        .get(url)
        .header("accept", "application/json")
        .send()?
        .error_for_status()?;
    Ok(resp.json()?)
}

/// Discover the server's authorization setup (blocking; run outside Tokio).
fn discover(client: &reqwest::blocking::Client, server_url: &str) -> Result<(String, Value)> {
    let url = reqwest::Url::parse(server_url)?;
    // 1. Ask the server: a 401 names its protected-resource metadata.
    let probe = client
        .post(server_url)
        .header("accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {}}))
        .send()?;
    let hint = probe
        .headers()
        .get("www-authenticate")
        .and_then(|v| v.to_str().ok())
        .and_then(resource_metadata_hint);
    let origin = url.origin().ascii_serialization();
    let pr_url = hint.unwrap_or_else(|| format!("{origin}/.well-known/oauth-protected-resource"));
    let pr = get_json(client, &pr_url).context("fetch protected-resource metadata")?;
    let resource = pr["resource"]
        .as_str()
        .context("protected-resource metadata is missing its resource URL")?;
    if reqwest::Url::parse(resource).ok().as_ref() != Some(&url) || url.fragment().is_some() {
        bail!("protected-resource metadata audience differs from the configured MCP endpoint");
    }
    let resource = resource.to_string();
    let issuer = pr["authorization_servers"][0]
        .as_str()
        .context("protected-resource metadata names no authorization server")?;
    // 2. Authorization-server metadata (RFC 8414, else OpenID discovery).
    let is = reqwest::Url::parse(issuer)?;
    let path = is.path().trim_end_matches('/');
    let base = is.origin().ascii_serialization();
    let candidates = [
        format!("{base}/.well-known/oauth-authorization-server{path}"),
        format!("{base}/.well-known/openid-configuration{path}"),
        format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        ),
    ];
    let meta = candidates
        .iter()
        .find_map(|u| get_json(client, u).ok())
        .context("fetch authorization-server metadata")?;
    Ok((resource, meta))
}

/// Log in to a remote MCP server: discovery, registration if needed, then
/// the browser step (`on_url` gets the URL to open on the user's machine).
/// Blocking; call it outside any Tokio runtime.
pub fn login<F>(paths: &Paths, server: &str, cfg: &McpServerCfg, mut on_url: F) -> Result<()>
where
    F: FnMut(&str),
{
    if cfg.url.is_empty() {
        return Err(anyhow!(
            "MCP server '{server}' has no url; OAuth applies to http servers"
        ));
    }
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()?;
    let (resource, meta) = discover(&client, &cfg.url)?;
    let field = |k: &str| meta[k].as_str().map(str::to_string);
    let authorize_url = field("authorization_endpoint").context("no authorization_endpoint")?;
    let token_url = field("token_endpoint").context("no token_endpoint")?;
    let scopes = meta["scopes_supported"]
        .as_array()
        .map(|s| {
            s.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let configured_client = cfg.oauth_client_id.clone();
    let registration = field("registration_endpoint");
    // A client registered by an earlier login for this server and token
    // endpoint is reused (same callback port), not registered again (#866).
    let earlier = load_named_secret(paths, &secret_name(server)).filter(|r| {
        r["token_url"].as_str() == Some(token_url.as_str()) && record_matches_server(r, &cfg.url)
    });
    let reuse = earlier.as_ref().and_then(|r| {
        Some((
            r["client_id"]
                .as_str()
                .filter(|c| !c.is_empty())?
                .to_string(),
            about_from_record(r).redirect_port?,
        ))
    });
    let mut about = LoginAbout {
        server_url: cfg.url.clone(),
        revocation_url: field("revocation_endpoint"),
        redirect_port: None,
    };
    match login_flow(
        &client,
        &resource,
        &authorize_url,
        &token_url,
        &scopes,
        configured_client.clone(),
        registration.clone(),
        reuse.clone(),
        server,
        &mut about,
        &mut on_url,
    ) {
        Ok((tokens, used)) => {
            save_named_secret(paths, &secret_name(server), &record(&tokens, &used, &about))
        }
        // The old callback port is taken: register afresh on a new one.
        Err(e) if reuse.is_some() && format!("{e:#}").contains("bind OAuth callback") => {
            let (tokens, used) = login_flow(
                &client,
                &resource,
                &authorize_url,
                &token_url,
                &scopes,
                configured_client,
                registration,
                None,
                server,
                &mut about,
                &mut on_url,
            )?;
            save_named_secret(paths, &secret_name(server), &record(&tokens, &used, &about))
        }
        Err(e) => Err(e),
    }
}

/// One browser login: with `reuse` (client id, callback port) the earlier
/// registration is used; otherwise a configured client id, else dynamic
/// registration.
#[allow(clippy::too_many_arguments)]
fn login_flow<F: FnMut(&str)>(
    client: &reqwest::blocking::Client,
    resource: &str,
    authorize_url: &str,
    token_url: &str,
    scopes: &str,
    configured_client: Option<String>,
    registration: Option<String>,
    reuse: Option<(String, u16)>,
    server: &str,
    about: &mut LoginAbout,
    on_url: F,
) -> Result<(OAuthTokens, AuthCfg)> {
    let mut used = AuthCfg::default();
    let port = reuse.as_ref().map_or(0, |(_, p)| *p);
    let mut seen_port = None;
    let tokens = run_code_flow(
        port,
        |redirect_uri| {
            seen_port = reqwest::Url::parse(redirect_uri)
                .ok()
                .and_then(|u| u.port());
            let client_id = match (reuse.map(|(c, _)| c).or(configured_client), registration) {
                (Some(id), _) if !id.is_empty() => id,
                (_, Some(endpoint)) => {
                    // Dynamic client registration (RFC 7591): a public client.
                    let reg: Value = client
                        .post(&endpoint)
                        .json(&json!({
                            "client_name": "Formless",
                            "redirect_uris": [redirect_uri],
                            "grant_types": ["authorization_code", "refresh_token"],
                            "response_types": ["code"],
                            "token_endpoint_auth_method": "none",
                        }))
                        .send()?
                        .error_for_status()?
                        .json()?;
                    reg["client_id"]
                        .as_str()
                        .context("registration returned no client_id")?
                        .to_string()
                }
                _ => {
                    return Err(anyhow!(
                    "the server offers no client registration; set oauth_client_id for '{server}'"
                ))
                }
            };
            let mut auth = AuthCfg {
                mode: "oauth".into(),
                authorize_url: authorize_url.to_string(),
                token_url: token_url.to_string(),
                client_id,
                scopes: scopes.to_string(),
                ..Default::default()
            };
            // RFC 8707: tokens are bound to this server.
            auth.extra_authorize_params
                .insert("resource".into(), resource.to_string());
            auth.extra_token_params
                .insert("resource".into(), resource.to_string());
            used = auth.clone();
            Ok(auth)
        },
        on_url,
        std::time::Duration::from_secs(300),
    )?;
    about.redirect_port = seen_port;
    Ok((tokens, used))
}
