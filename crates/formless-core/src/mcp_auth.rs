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
use crate::mcp::McpRequestFailure;
use crate::Paths;
use std::time::Duration;

const MCP_REFRESH_LOCK_WAIT: Duration = Duration::from_secs(30);
const MCP_LOGIN_CHANGE_LOCK_WAIT: Duration = Duration::from_secs(35);

async fn acquire_server_lock(paths: &Paths, server: &str, wait: Duration) -> Result<std::fs::File> {
    if !server_name_is_safe(server) {
        bail!("invalid MCP server name");
    }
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

fn resource_url(url: &str) -> Option<reqwest::Url> {
    reqwest::Url::parse(url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.fragment().is_none())
}

/// Compare every recorded audience binding. Older records may have only
/// the resource or the server URL; an entirely unbound record needs login.
fn record_matches_server(record: &Value, server_url: &str) -> bool {
    let Some(expected) = resource_url(server_url) else {
        return false;
    };
    let mut bound = false;
    for field in ["server_url", "resource"] {
        match &record[field] {
            Value::Null => continue,
            Value::String(url) if url.is_empty() => continue,
            Value::String(url) if resource_url(url).as_ref() == Some(&expected) => bound = true,
            _ => return false,
        }
    }
    bound
}

/// None means no saved login; false means a saved login has a stale audience.
pub(crate) fn login_binding(paths: &Paths, server: &str, server_url: &str) -> Option<bool> {
    stored_login_record(paths, server).map(|record| record_matches_server(&record, server_url))
}

/// The name-only API can resolve a configured endpoint only for on-disk profiles.
fn configured_endpoint(paths: &Paths, server: &str) -> Result<Option<String>> {
    if !paths.config_file().try_exists()? {
        return Ok(None);
    }
    let cfg = crate::Config::load_file_only(paths)?;
    let endpoint = cfg
        .mcp
        .servers
        .get(server)
        .filter(|cfg| cfg.transport == "http")
        .context("no configured HTTP server for this MCP login")?;
    Ok(Some(endpoint.url.clone()))
}

fn profile_has_login(record: Option<&Value>, endpoint: Option<&str>) -> bool {
    record.is_some_and(|rec| endpoint.is_none_or(|url| record_matches_server(rec, url)))
}

/// With no profile file this reports record presence only, not authentication
/// readiness. The daemon always passes its live URL to login_binding instead.
pub fn has_login(paths: &Paths, server: &str) -> bool {
    let Ok(endpoint) = configured_endpoint(paths, server) else {
        return false;
    };
    profile_has_login(
        stored_login_record(paths, server).as_ref(),
        endpoint.as_deref(),
    )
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

/// Wait for token rotation outside the daemon's synchronous config edit.
pub(crate) async fn lock_for_login_change(paths: &Paths, server: &str) -> Result<std::fs::File> {
    acquire_server_lock(paths, server, MCP_LOGIN_CHANGE_LOCK_WAIT).await
}

/// Local deletion must complete before a server's name can be released.
pub(crate) fn clear_login_locked(paths: &Paths, server: &str, _lock: &std::fs::File) -> Result<()> {
    let left = delete_login_record(paths, server);
    if !left.is_empty() {
        bail!(
            "could not delete MCP OAuth credentials for '{server}': {}",
            left.join(", ")
        );
    }
    Ok(())
}

async fn logout_inner(paths: &Paths, server: &str, revoke: bool) -> Result<Vec<String>> {
    let lock = lock_for_login_change(paths, server).await?;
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
    lock: std::fs::File,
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
    clear_login_locked(paths, server, &lock)?;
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
    let Some(tokens) = bound_tokens(&rec, server_url)? else {
        return Ok(None);
    };
    if !tokens.is_expired(now_epoch()) {
        return Ok(Some(tokens.access_token));
    }
    refresh_observed(paths, server, server_url, &tokens.access_token)
        .await
        .map(Some)
}

fn bound_tokens(rec: &Value, server_url: &str) -> Result<Option<OAuthTokens>> {
    if !record_matches_server(rec, server_url) {
        return Ok(None);
    }
    Ok(Some(serde_json::from_value(rec["tokens"].clone())?))
}

fn tokens_for_server(rec: &Value, server: &str, server_url: &str) -> Result<OAuthTokens> {
    bound_tokens(rec, server_url)?.ok_or_else(|| {
        anyhow::Error::new(McpRequestFailure::authentication(format!(
            "the stored login for MCP server '{server}' was made for another endpoint or resource: run `formless mcp login {server}`"
        )))
    })
}

fn required_login(paths: &Paths, server: &str) -> Result<Value> {
    load_named_secret(paths, &secret_name(server)).ok_or_else(|| {
        anyhow::Error::new(McpRequestFailure::authentication(format!(
            "MCP server '{server}' needs authorization: run `formless mcp login {server}`"
        )))
    })
}

/// Explicitly refresh the login observed at the start of this call.
pub async fn refresh(paths: &Paths, server: &str) -> Result<String> {
    let rec = required_login(paths, server)?;
    let endpoint =
        configured_endpoint(paths, server)?.unwrap_or_else(|| about_from_record(&rec).server_url);
    let tokens = tokens_for_server(&rec, server, &endpoint)?;
    refresh_observed(paths, server, &endpoint, &tokens.access_token).await
}

/// Carry the token that actually expired or received a 401 into the per-server
/// lock. Reading it again before taking the lock would miss a rotation that
/// completed while the challenge was in flight (#942). Keep refresh detached
/// and bounded so cancellation cannot discard a rotated login (#865).
pub(crate) async fn refresh_observed(
    paths: &Paths,
    server: &str,
    server_url: &str,
    observed: &str,
) -> Result<String> {
    let paths = paths.clone();
    let server = server.to_owned();
    let server_url = server_url.to_owned();
    let observed = observed.to_owned();
    tokio::spawn(async move { refresh_inner(&paths, &server, &server_url, &observed).await })
        .await
        .context("MCP OAuth refresh task failed")?
}

fn refresh_requires_login(error: &anyhow::Error) -> bool {
    crate::auth::oauth_error_code(error).as_deref() == Some("invalid_grant")
}

async fn refresh_inner(
    paths: &Paths,
    server: &str,
    server_url: &str,
    observed: &str,
) -> Result<String> {
    let _file = acquire_server_lock(paths, server, MCP_REFRESH_LOCK_WAIT).await?;
    let rec = required_login(paths, server)?;
    let tokens = tokens_for_server(&rec, server, server_url)?;
    if observed != tokens.access_token && !tokens.is_expired(now_epoch()) {
        return Ok(tokens.access_token);
    }
    let auth = auth_from_record(&rec);
    if tokens.refresh_token.as_deref().is_none_or(str::is_empty) {
        return Err(McpRequestFailure::authentication(format!(
            "MCP server '{server}' needs authorization: run `formless mcp login {server}`"
        ))
        .into());
    }
    let fresh = match refresh_tokens(&auth, &tokens).await {
        Ok(fresh) => fresh,
        Err(error) if refresh_requires_login(&error) => {
            return Err(error.context(McpRequestFailure::authentication(format!(
                "MCP server '{server}' needs authorization: run `formless mcp login {server}`"
            ))));
        }
        Err(error) => {
            return Err(error).with_context(|| format!("refresh MCP login for '{server}'"));
        }
    };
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

fn get_json(client: &reqwest::blocking::Client, url: &str) -> reqwest::Result<Value> {
    let resp = client
        .get(url)
        .header("accept", "application/json")
        .send()?
        .error_for_status()?;
    resp.json()
}

/// Only a missing path document (HTTP 404) permits the MCP root fallback.
/// A server hint is authoritative. Validate any returned document exactly once.
fn protected_metadata(
    endpoint: &reqwest::Url,
    hint: Option<&str>,
    mut fetch: impl FnMut(&str) -> Result<Option<Value>>,
) -> Result<Value> {
    const MISSING: &str = "protected-resource metadata not found";
    if let Some(url) = hint {
        return fetch(url)?.context(MISSING);
    }
    // RFC 9728 §3.1: insert the well-known suffix before the path and query.
    // Remove one terminating slash for lookup only, not for audience validation.
    let root = format!(
        "{}/.well-known/oauth-protected-resource",
        endpoint.origin().ascii_serialization()
    );
    let path = endpoint.path().strip_suffix('/').unwrap_or(endpoint.path());
    let mut target = format!("{root}{path}");
    if let Some(query) = endpoint.query() {
        target.push('?');
        target.push_str(query);
    }
    match fetch(&target)? {
        None if target != root => fetch(&root)?.context(MISSING),
        document => document.context(MISSING),
    }
}

fn discovery_resource(metadata: &Value, endpoint: &reqwest::Url) -> Result<String> {
    let resource = metadata["resource"]
        .as_str()
        .context("protected-resource metadata is missing its resource URL")?;
    if resource_url(resource).as_ref() != Some(endpoint) {
        bail!("protected-resource metadata audience differs from the configured MCP endpoint");
    }
    Ok(resource.to_string())
}

/// Discover the server's authorization setup (blocking; run outside Tokio).
fn discover(client: &reqwest::blocking::Client, server_url: &str) -> Result<(String, Value)> {
    let url = resource_url(server_url).context("invalid MCP OAuth resource URL")?;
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
    let pr = protected_metadata(&url, hint.as_deref(), |target| {
        match get_json(client, target) {
            Err(err) if err.status() == Some(reqwest::StatusCode::NOT_FOUND) => Ok(None),
            result => Ok(Some(result?)),
        }
    })
    .context("fetch protected-resource metadata")?;
    let resource = discovery_resource(&pr, &url)?;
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
    // Serialize the browser flow with removal, logout and refresh for this
    // server only. A pending login must not save a new record after removal.
    let _lock = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(lock_for_login_change(paths, server))?;
    if paths.config_file().try_exists()?
        && crate::Config::load_file_only(paths)?
            .mcp
            .servers
            .get(server)
            != Some(cfg)
    {
        bail!("MCP server '{server}' changed before login; reload the configuration");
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

#[cfg(test)]
mod refresh_failure_tests {
    use super::refresh_requires_login;
    use crate::auth::OAuthTokenFailure;

    #[test]
    fn only_structured_invalid_grant_requires_reauthorization() {
        let invalid_grant = anyhow::Error::new(OAuthTokenFailure::new(
            Some("invalid_grant".into()),
            400,
            "refresh token rejected",
        ));
        let transient = anyhow::Error::new(OAuthTokenFailure::new(
            Some("temporarily_unavailable".into()),
            503,
            "token service unavailable",
        ));

        assert!(refresh_requires_login(&invalid_grant));
        assert!(!refresh_requires_login(&transient));
        assert!(!refresh_requires_login(&anyhow::anyhow!("invalid_grant")));
    }
}

#[cfg(test)]
mod resource_binding_tests {
    use super::*;

    #[test]
    fn resource_binding_keeps_single_field_profiles_and_requires_consistent_identifiers() {
        let endpoint = "https://example.invalid/mcp?team=a";
        let canonical = "https://EXAMPLE.invalid:443/mcp?team=a";
        for record in [
            json!({"server_url":endpoint}),
            json!({"resource":canonical}),
            json!({"server_url":canonical,"resource":endpoint}),
        ] {
            assert!(record_matches_server(&record, endpoint));
        }
        for record in [
            json!({}),
            json!({"server_url":endpoint,"resource":"https://example.invalid/mcp?team=b"}),
            json!({"server_url":"https://example.invalid/other","resource":endpoint}),
            json!({"resource":false}),
        ] {
            assert!(!record_matches_server(&record, endpoint));
        }
    }

    #[test]
    fn name_only_login_reports_presence_only_when_no_endpoint_is_available() {
        let endpoint = "https://example.invalid/mcp";
        let record = json!({"resource":endpoint});
        assert!(!profile_has_login(None, None));
        assert!(profile_has_login(Some(&record), None));
        assert!(profile_has_login(Some(&record), Some(endpoint)));
        assert!(!profile_has_login(
            Some(&record),
            Some("https://example.invalid/other")
        ));
        let legacy = json!({});
        assert!(profile_has_login(Some(&legacy), None));
        assert!(!profile_has_login(Some(&legacy), Some(endpoint)));
    }

    #[test]
    fn path_metadata_keeps_query_and_original_resource() {
        let url = "https://example.invalid:8443/team%20one/mcp/?view=read%2Bwrite&lang=en";
        let endpoint = resource_url(url).unwrap();
        let mut seen = Vec::new();
        let doc = protected_metadata(&endpoint, None, |location| {
            seen.push(location.to_owned());
            Ok(Some(json!({"resource":url})))
        })
        .unwrap();
        assert_eq!(discovery_resource(&doc, &endpoint).unwrap(), url);
        assert_eq!(seen, ["https://example.invalid:8443/.well-known/oauth-protected-resource/team%20one/mcp?view=read%2Bwrite&lang=en"]);
    }

    #[test]
    fn absent_path_metadata_tries_root_once_and_never_overrides_a_hint() {
        let url = "https://example.invalid/team/mcp";
        let endpoint = resource_url(url).unwrap();
        let root = "https://example.invalid/.well-known/oauth-protected-resource";
        let mut seen = Vec::new();
        let doc = protected_metadata(&endpoint, None, |location| {
            seen.push(location.to_owned());
            Ok((location == root).then(|| json!({"resource":url})))
        })
        .unwrap();
        assert_eq!(discovery_resource(&doc, &endpoint).unwrap(), url);
        assert_eq!(seen, [format!("{root}/team/mcp"), root.to_string()]);

        let hint = "https://example.invalid/metadata";
        for (url, hint, only) in [
            (url, Some(hint), hint),
            ("https://example.invalid/", None, root),
        ] {
            seen.clear();
            let endpoint = resource_url(url).unwrap();
            assert!(protected_metadata(&endpoint, hint, |location| {
                seen.push(location.to_owned());
                Ok(None)
            })
            .is_err());
            assert_eq!(seen, [only]);
        }
    }

    #[test]
    fn absent_root_query_metadata_tries_bare_root_without_changing_the_resource() {
        let url = "https://example.invalid/?lang=en";
        let endpoint = resource_url(url).unwrap();
        let root = "https://example.invalid/.well-known/oauth-protected-resource";
        let mut seen = Vec::new();
        let doc = protected_metadata(&endpoint, None, |location| {
            seen.push(location.to_owned());
            Ok((location == root).then(|| json!({"resource":url})))
        })
        .unwrap();
        assert_eq!(seen, [format!("{root}?lang=en"), root.to_string()]);
        assert_eq!(discovery_resource(&doc, &endpoint).unwrap(), url);
        check_existing_or_failed_metadata(url);
    }

    #[test]
    fn existing_or_failed_path_metadata_never_falls_back() {
        check_existing_or_failed_metadata("https://example.invalid/team/mcp");
    }

    fn check_existing_or_failed_metadata(url: &str) {
        let endpoint = resource_url(url).unwrap();
        for result in [
            Err(anyhow!("access denied")),
            Err(anyhow!("invalid JSON")),
            Ok(Some(json!({}))),
            Ok(Some(json!({"resource":"https://example.invalid/"}))),
        ] {
            let mut first = Some(result);
            let doc = protected_metadata(&endpoint, None, |_| {
                first
                    .take()
                    .expect("only the qualified document is consulted")
            });
            assert!(doc
                .and_then(|doc| discovery_resource(&doc, &endpoint))
                .is_err());
            assert!(first.is_none());
        }
    }

    #[test]
    fn discovery_requires_an_explicit_matching_http_resource() {
        let endpoint = resource_url("https://example.invalid/mcp").unwrap();
        let resource = "https://EXAMPLE.invalid:443/mcp";
        assert_eq!(
            discovery_resource(&json!({"resource":resource}), &endpoint).unwrap(),
            resource
        );
        for metadata in [
            json!({}),
            json!({"resource":"https://example.invalid/other"}),
            json!({"resource":"https://example.invalid/mcp#fragment"}),
        ] {
            assert!(discovery_resource(&metadata, &endpoint).is_err());
        }
    }
}
