use std::{
    collections::BTreeMap,
    env, fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{
    blocking::Client,
    header::{ACCEPT, CONTENT_TYPE, WWW_AUTHENTICATE},
};
use serde_json::{Map, Value, json};
use url::Url;

pub const REMOTE_ENDPOINT: &str = "https://mcp.paper.design";
const REFRESH_SKEW_SECS: u64 = 60;
const MIN_LOGIN_WAIT_SECS: u64 = 180;
const DEFAULT_SCOPES: &[&str] = &["openid", "profile", "email", "offline_access"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAuth {
    pub endpoint: String,
    pub resource: String,
    pub issuer: Option<String>,
    pub token_endpoint: String,
    pub revocation_endpoint: Option<String>,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<u64>,
    pub scope: Option<String>,
}

impl StoredAuth {
    fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            endpoint: value.get("endpoint")?.as_str()?.to_owned(),
            resource: value.get("resource")?.as_str()?.to_owned(),
            issuer: value
                .get("issuer")
                .and_then(Value::as_str)
                .map(str::to_owned),
            token_endpoint: value.get("tokenEndpoint")?.as_str()?.to_owned(),
            revocation_endpoint: value
                .get("revocationEndpoint")
                .and_then(Value::as_str)
                .map(str::to_owned),
            client_id: value.get("clientId")?.as_str()?.to_owned(),
            client_secret: value
                .get("clientSecret")
                .and_then(Value::as_str)
                .map(str::to_owned),
            access_token: value.get("accessToken")?.as_str()?.to_owned(),
            refresh_token: value
                .get("refreshToken")
                .and_then(Value::as_str)
                .map(str::to_owned),
            expires_at: value.get("expiresAt").and_then(Value::as_u64),
            scope: value
                .get("scope")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("endpoint".into(), json!(self.endpoint));
        object.insert("resource".into(), json!(self.resource));
        if let Some(issuer) = &self.issuer {
            object.insert("issuer".into(), json!(issuer));
        }
        object.insert("tokenEndpoint".into(), json!(self.token_endpoint));
        if let Some(revocation_endpoint) = &self.revocation_endpoint {
            object.insert("revocationEndpoint".into(), json!(revocation_endpoint));
        }
        object.insert("clientId".into(), json!(self.client_id));
        if let Some(client_secret) = &self.client_secret {
            object.insert("clientSecret".into(), json!(client_secret));
        }
        object.insert("accessToken".into(), json!(self.access_token));
        if let Some(refresh_token) = &self.refresh_token {
            object.insert("refreshToken".into(), json!(refresh_token));
        }
        if let Some(expires_at) = self.expires_at {
            object.insert("expiresAt".into(), json!(expires_at));
        }
        if let Some(scope) = &self.scope {
            object.insert("scope".into(), json!(scope));
        }
        Value::Object(object)
    }

    fn is_expired_at(&self, now: u64, skew: u64) -> bool {
        self.expires_at
            .is_some_and(|expires_at| now.saturating_add(skew) >= expires_at)
    }
}

pub fn normalize_endpoint(endpoint: &str) -> String {
    endpoint.trim().trim_end_matches('/').to_owned()
}

pub fn is_local_endpoint(endpoint: &str) -> bool {
    let Ok(url) = Url::parse(endpoint) else {
        return false;
    };
    matches!(
        url.host_str(),
        Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
    )
}

pub fn auth_file_path() -> PathBuf {
    crate::state::state_dir().join("auth.json")
}

pub fn auth_status(endpoint: &str) -> Value {
    let normalized = normalize_endpoint(endpoint);
    if env_bearer_token().is_some() {
        return json!({
            "authenticated": true,
            "endpoint": normalized,
            "source": "env",
            "expiresAt": Value::Null,
            "expired": false,
            "hasRefreshToken": false
        });
    }
    match read_stored_auth(&normalized) {
        Ok(Some(stored)) => {
            let now = now_unix_secs();
            json!({
                "authenticated": true,
                "endpoint": normalized,
                "source": "stored",
                "issuer": stored.issuer,
                "expiresAt": stored.expires_at,
                "expired": stored.is_expired_at(now, 0),
                "hasRefreshToken": stored.refresh_token.is_some(),
                "scope": stored.scope
            })
        }
        _ => json!({
            "authenticated": false,
            "endpoint": normalized,
            "source": "none",
            "expiresAt": Value::Null,
            "expired": false,
            "hasRefreshToken": false
        }),
    }
}

pub fn resolve_bearer_token(endpoint: &str, timeout: Duration) -> Result<Option<String>> {
    if let Some(token) = env_bearer_token() {
        return Ok(Some(token));
    }
    let normalized = normalize_endpoint(endpoint);
    let Some(stored) = read_stored_auth(&normalized)? else {
        return Ok(None);
    };
    let now = now_unix_secs();
    if stored.is_expired_at(now, REFRESH_SKEW_SECS)
        && let Some(refresh_token) = stored.refresh_token.as_deref()
    {
        match refresh_stored_auth(&stored, refresh_token, timeout) {
            Ok(updated) => {
                write_stored_auth(&updated)?;
                return Ok(Some(updated.access_token));
            }
            Err(error) => {
                if !stored.is_expired_at(now, 0) {
                    return Ok(Some(stored.access_token));
                }
                return Err(error).context(format!(
                    "authentication required: stored Paper credentials for {normalized} expired and refresh failed; run `paper login`"
                ));
            }
        }
    }
    Ok(Some(stored.access_token))
}

pub fn force_refresh_bearer_token(endpoint: &str, timeout: Duration) -> Result<Option<String>> {
    if env_bearer_token().is_some() {
        return Ok(None);
    }
    let normalized = normalize_endpoint(endpoint);
    let Some(stored) = read_stored_auth(&normalized)? else {
        return Ok(None);
    };
    let Some(refresh_token) = stored.refresh_token.as_deref() else {
        return Ok(None);
    };
    let updated = refresh_stored_auth(&stored, refresh_token, timeout)?;
    write_stored_auth(&updated)?;
    Ok(Some(updated.access_token))
}

pub fn login(endpoint: &str, no_browser: bool, timeout: Duration) -> Result<Value> {
    let normalized = normalize_endpoint(endpoint);
    let http = Client::builder()
        .timeout(timeout)
        .build()
        .context("failed to construct HTTP client for Paper login")?;

    let protected = discover_protected_resource(&http, &normalized)?;
    let auth_server = discover_authorization_server(&http, &protected.authorization_server)?;

    let listener = TcpListener::bind("127.0.0.1:0")
        .context("failed to bind local OAuth callback listener on 127.0.0.1")?;
    let port = listener
        .local_addr()
        .context("failed to read local OAuth callback port")?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");

    let registration = register_client(&http, &auth_server.registration_endpoint, &redirect_uri)?;
    let verifier = generate_random_token(32)?;
    let challenge = pkce_s256(&verifier);
    let state = generate_random_token(24)?;
    let scopes = choose_scopes(&auth_server.scopes_supported);

    let authorize_url = build_authorize_url(
        &auth_server.authorization_endpoint,
        &registration.client_id,
        &redirect_uri,
        &challenge,
        &state,
        &protected.resource,
        &scopes,
    )?;

    eprintln!("Open this URL in your browser to sign in to Paper:\n  {authorize_url}");
    if !no_browser {
        if let Err(error) = open_in_browser(&authorize_url) {
            eprintln!("note: could not open browser automatically ({error}); open the URL above");
        } else {
            eprintln!("Waiting for sign-in confirmation in your browser...");
        }
    } else {
        eprintln!("Waiting for sign-in confirmation...");
    }

    let wait_timeout = timeout.max(Duration::from_secs(MIN_LOGIN_WAIT_SECS));
    let code = wait_for_oauth_callback(&listener, &state, wait_timeout)?;
    let token_response = exchange_authorization_code(
        &http,
        &auth_server.token_endpoint,
        &registration,
        &code,
        &redirect_uri,
        &verifier,
        &protected.resource,
    )?;

    let stored = StoredAuth {
        endpoint: normalized.clone(),
        resource: protected.resource,
        issuer: auth_server.issuer,
        token_endpoint: auth_server.token_endpoint,
        revocation_endpoint: auth_server.revocation_endpoint,
        client_id: registration.client_id,
        client_secret: registration.client_secret,
        access_token: token_response.access_token,
        refresh_token: token_response.refresh_token,
        expires_at: token_response.expires_at,
        scope: token_response.scope,
    };
    write_stored_auth(&stored)?;
    crate::state::write_active_endpoint(&stored.endpoint)?;

    Ok(json!({
        "authenticated": true,
        "endpoint": stored.endpoint,
        "defaultEndpoint": true,
        "issuer": stored.issuer,
        "expiresAt": stored.expires_at,
        "hasRefreshToken": stored.refresh_token.is_some(),
        "scope": stored.scope
    }))
}

pub fn logout(endpoint: &str, timeout: Duration) -> Result<Value> {
    let normalized = normalize_endpoint(endpoint);
    let existing = remove_stored_auth(&normalized)?;
    if let Ok(Some(active)) = crate::state::read_active_endpoint()
        && normalize_endpoint(&active) == normalized
    {
        crate::state::clear_active_endpoint()?;
    }
    if let Some(stored) = &existing
        && let Some(revocation_endpoint) = stored.revocation_endpoint.as_deref()
        && let Ok(http) = Client::builder().timeout(timeout).build()
    {
        if let Some(refresh_token) = stored.refresh_token.as_deref() {
            let _ = revoke_token(
                &http,
                revocation_endpoint,
                &stored.client_id,
                stored.client_secret.as_deref(),
                refresh_token,
                "refresh_token",
            );
        }
        let _ = revoke_token(
            &http,
            revocation_endpoint,
            &stored.client_id,
            stored.client_secret.as_deref(),
            &stored.access_token,
            "access_token",
        );
    }
    Ok(json!({
        "loggedOut": true,
        "endpoint": normalized,
        "wasAuthenticated": existing.is_some()
    }))
}

fn env_bearer_token() -> Option<String> {
    env::var("PAPER_TOKEN")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

struct ProtectedResourceMetadata {
    resource: String,
    authorization_server: String,
}

fn discover_protected_resource(http: &Client, endpoint: &str) -> Result<ProtectedResourceMetadata> {
    let mut candidate_urls = Vec::new();
    if let Ok(probe) = http
        .post(endpoint)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json, text/event-stream")
        .body("{}")
        .send()
        && let Some(header) = probe
            .headers()
            .get(WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok())
        && let Some(url) = extract_resource_metadata_url(header)
    {
        candidate_urls.push(url);
    }

    if let Ok(parsed) = Url::parse(endpoint) {
        let origin = parsed.origin().ascii_serialization();
        let path = parsed.path().trim_end_matches('/');
        if !path.is_empty() && path != "/" {
            candidate_urls.push(format!(
                "{origin}/.well-known/oauth-protected-resource{path}"
            ));
        }
        candidate_urls.push(format!("{origin}/.well-known/oauth-protected-resource"));
    }

    let mut last_error = None;
    for url in candidate_urls {
        match fetch_json(http, &url) {
            Ok(metadata) => {
                let resource = metadata
                    .get("resource")
                    .and_then(Value::as_str)
                    .map(normalize_endpoint)
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| endpoint.to_owned());
                let authorization_server = metadata
                    .get("authorization_servers")
                    .and_then(Value::as_array)
                    .and_then(|servers| servers.first())
                    .and_then(Value::as_str)
                    .map(normalize_endpoint)
                    .filter(|value| !value.is_empty())
                    .with_context(|| {
                        format!("{url} did not advertise any authorization_servers")
                    })?;
                return Ok(ProtectedResourceMetadata {
                    resource,
                    authorization_server,
                });
            }
            Err(error) => last_error = Some(error),
        }
    }

    Err(last_error.unwrap_or_else(|| {
        anyhow!("could not discover OAuth protected resource metadata for {endpoint}")
    }))
}

struct AuthorizationServerMetadata {
    issuer: Option<String>,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: String,
    revocation_endpoint: Option<String>,
    scopes_supported: Vec<String>,
}

fn discover_authorization_server(
    http: &Client,
    auth_server: &str,
) -> Result<AuthorizationServerMetadata> {
    let base = normalize_endpoint(auth_server);
    let candidates = [
        format!("{base}/.well-known/oauth-authorization-server"),
        format!("{base}/.well-known/openid-configuration"),
    ];
    let mut last_error = None;
    for url in candidates {
        match fetch_json(http, &url) {
            Ok(metadata) => {
                let authorization_endpoint = metadata
                    .get("authorization_endpoint")
                    .and_then(Value::as_str)
                    .with_context(|| format!("{url} is missing authorization_endpoint"))?
                    .to_owned();
                let token_endpoint = metadata
                    .get("token_endpoint")
                    .and_then(Value::as_str)
                    .with_context(|| format!("{url} is missing token_endpoint"))?
                    .to_owned();
                let registration_endpoint = metadata
                    .get("registration_endpoint")
                    .and_then(Value::as_str)
                    .with_context(|| format!("{url} does not advertise registration_endpoint"))?
                    .to_owned();
                let revocation_endpoint = metadata
                    .get("revocation_endpoint")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let issuer = metadata
                    .get("issuer")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let scopes_supported = metadata
                    .get("scopes_supported")
                    .and_then(Value::as_array)
                    .map(|scopes| {
                        scopes
                            .iter()
                            .filter_map(|scope| scope.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                return Ok(AuthorizationServerMetadata {
                    issuer,
                    authorization_endpoint,
                    token_endpoint,
                    registration_endpoint,
                    revocation_endpoint,
                    scopes_supported,
                });
            }
            Err(error) => last_error = Some(error),
        }
    }

    Err(last_error.unwrap_or_else(|| {
        anyhow!("could not discover OAuth authorization server metadata for {auth_server}")
    }))
}

struct RegisteredClient {
    client_id: String,
    client_secret: Option<String>,
}

fn register_client(
    http: &Client,
    registration_endpoint: &str,
    redirect_uri: &str,
) -> Result<RegisteredClient> {
    let response = http
        .post(registration_endpoint)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json")
        .json(&json!({
            "client_name": "paper-cli",
            "redirect_uris": [redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none"
        }))
        .send()
        .with_context(|| format!("OAuth client registration failed at {registration_endpoint}"))?;
    let status = response.status();
    let body = response
        .text()
        .context("failed to read OAuth registration response")?;
    if !status.is_success() {
        bail!("OAuth client registration failed (HTTP {status}): {body}");
    }
    let payload: Value =
        serde_json::from_str(&body).context("OAuth registration returned invalid JSON")?;
    let client_id = payload
        .get("client_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .context("OAuth registration response is missing client_id")?
        .to_owned();
    let client_secret = payload
        .get("client_secret")
        .and_then(Value::as_str)
        .filter(|secret| !secret.is_empty())
        .map(str::to_owned);
    Ok(RegisteredClient {
        client_id,
        client_secret,
    })
}

fn choose_scopes(supported: &[String]) -> Vec<String> {
    if supported.is_empty() {
        return DEFAULT_SCOPES.iter().map(|s| (*s).to_owned()).collect();
    }
    let selected = DEFAULT_SCOPES
        .iter()
        .filter(|scope| supported.iter().any(|item| item == *scope))
        .map(|scope| (*scope).to_owned())
        .collect::<Vec<_>>();
    if selected.is_empty() {
        supported.to_vec()
    } else {
        selected
    }
}

fn build_authorize_url(
    authorization_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
    resource: &str,
    scopes: &[String],
) -> Result<String> {
    let mut url = Url::parse(authorization_endpoint)
        .with_context(|| format!("invalid authorization_endpoint `{authorization_endpoint}`"))?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("response_type", "code");
        query.append_pair("client_id", client_id);
        query.append_pair("redirect_uri", redirect_uri);
        query.append_pair("code_challenge", code_challenge);
        query.append_pair("code_challenge_method", "S256");
        query.append_pair("state", state);
        query.append_pair("resource", resource);
        if !scopes.is_empty() {
            query.append_pair("scope", &scopes.join(" "));
        }
    }
    Ok(url.into())
}

fn wait_for_oauth_callback(
    listener: &TcpListener,
    expected_state: &str,
    timeout: Duration,
) -> Result<String> {
    listener
        .set_nonblocking(true)
        .context("failed to configure local OAuth callback listener")?;
    let deadline = Instant::now() + timeout;

    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                if let Some(outcome) = handle_callback_connection(&mut stream, expected_state)? {
                    return outcome;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    bail!(
                        "timed out waiting for Paper sign-in callback after {}s; run `paper login` to try again",
                        timeout.as_secs()
                    );
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => {
                return Err(error).context("failed to accept local OAuth callback connection");
            }
        }
    }
}

fn handle_callback_connection(
    stream: &mut TcpStream,
    expected_state: &str,
) -> Result<Option<Result<String>>> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut buffer = [0u8; 8192];
    let bytes_read = match stream.read(&mut buffer) {
        Ok(0) => return Ok(None),
        Ok(n) => n,
        Err(_) => return Ok(None),
    };
    let request = String::from_utf8_lossy(&buffer[..bytes_read]);
    let request_line = request.lines().next().unwrap_or("");
    let target = request_line.split_whitespace().nth(1).unwrap_or("/");

    let parsed = Url::parse(&format!("http://127.0.0.1{target}"))
        .with_context(|| format!("invalid OAuth callback request `{target}`"))?;
    if parsed.path() != "/callback" {
        write_http_response(stream, "404 Not Found", "Not found")?;
        return Ok(None);
    }

    let params = parsed
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect::<BTreeMap<String, String>>();

    if let Some(error) = params.get("error") {
        let description = params
            .get("error_description")
            .map(String::as_str)
            .unwrap_or("Paper sign-in was cancelled or denied.");
        let body = format!(
            "<!doctype html><html><body style=\"font-family:system-ui,sans-serif;max-width:480px;margin:64px auto;padding:0 24px;\"><h2>Sign-in failed</h2><p>{}</p><p>You can close this tab and return to the terminal.</p></body></html>",
            escape_html(description)
        );
        let _ = write_http_response(stream, "400 Bad Request", &body);
        return Ok(Some(Err(anyhow!(
            "Paper sign-in failed ({error}): {description}"
        ))));
    }

    let returned_state = params.get("state").map(String::as_str).unwrap_or("");
    if returned_state != expected_state {
        let body = "<!doctype html><html><body style=\"font-family:system-ui,sans-serif;max-width:480px;margin:64px auto;padding:0 24px;\"><h2>Invalid state</h2><p>The sign-in state did not match this CLI session. Close this tab and run <code>paper login</code> again.</p></body></html>";
        let _ = write_http_response(stream, "400 Bad Request", body);
        return Ok(Some(Err(anyhow!(
            "OAuth callback state mismatch; run `paper login` again"
        ))));
    }

    let Some(code) = params.get("code").filter(|code| !code.is_empty()).cloned() else {
        let body = "<!doctype html><html><body style=\"font-family:system-ui,sans-serif;max-width:480px;margin:64px auto;padding:0 24px;\"><h2>Missing authorization code</h2><p>Close this tab and run <code>paper login</code> again.</p></body></html>";
        let _ = write_http_response(stream, "400 Bad Request", body);
        return Ok(Some(Err(anyhow!(
            "OAuth callback did not include an authorization code"
        ))));
    };

    let body = "<!doctype html><html><body style=\"font-family:system-ui,sans-serif;max-width:480px;margin:64px auto;padding:0 24px;\"><h2>Signed in to Paper CLI</h2><p>Authentication succeeded. You can close this tab and return to your terminal.</p></body></html>";
    let _ = write_http_response(stream, "200 OK", body);
    Ok(Some(Ok(code)))
}

fn write_http_response(stream: &mut TcpStream, status: &str, body: &str) -> Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: Option<u64>,
    scope: Option<String>,
}

fn exchange_authorization_code(
    http: &Client,
    token_endpoint: &str,
    client: &RegisteredClient,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
    resource: &str,
) -> Result<TokenResponse> {
    let mut form = vec![
        ("grant_type", "authorization_code".to_owned()),
        ("code", code.to_owned()),
        ("redirect_uri", redirect_uri.to_owned()),
        ("client_id", client.client_id.clone()),
        ("code_verifier", code_verifier.to_owned()),
        ("resource", resource.to_owned()),
    ];
    if let Some(secret) = &client.client_secret {
        form.push(("client_secret", secret.clone()));
    }
    post_token_form(http, token_endpoint, &form)
}

fn refresh_stored_auth(
    stored: &StoredAuth,
    refresh_token: &str,
    timeout: Duration,
) -> Result<StoredAuth> {
    let http = Client::builder()
        .timeout(timeout)
        .build()
        .context("failed to construct HTTP client for token refresh")?;
    let mut form = vec![
        ("grant_type", "refresh_token".to_owned()),
        ("refresh_token", refresh_token.to_owned()),
        ("client_id", stored.client_id.clone()),
        ("resource", stored.resource.clone()),
    ];
    if let Some(secret) = &stored.client_secret {
        form.push(("client_secret", secret.clone()));
    }
    let refreshed = post_token_form(&http, &stored.token_endpoint, &form)?;
    Ok(StoredAuth {
        endpoint: stored.endpoint.clone(),
        resource: stored.resource.clone(),
        issuer: stored.issuer.clone(),
        token_endpoint: stored.token_endpoint.clone(),
        revocation_endpoint: stored.revocation_endpoint.clone(),
        client_id: stored.client_id.clone(),
        client_secret: stored.client_secret.clone(),
        access_token: refreshed.access_token,
        refresh_token: refreshed
            .refresh_token
            .or_else(|| stored.refresh_token.clone()),
        expires_at: refreshed.expires_at,
        scope: refreshed.scope.or_else(|| stored.scope.clone()),
    })
}

fn post_token_form(
    http: &Client,
    token_endpoint: &str,
    form: &[(&str, String)],
) -> Result<TokenResponse> {
    let response = http
        .post(token_endpoint)
        .header(ACCEPT, "application/json")
        .form(form)
        .send()
        .with_context(|| format!("OAuth token request failed at {token_endpoint}"))?;
    let status = response.status();
    let body = response
        .text()
        .context("failed to read OAuth token response")?;
    if !status.is_success() {
        bail!("OAuth token exchange failed (HTTP {status}): {body}");
    }
    let payload: Value =
        serde_json::from_str(&body).context("OAuth token endpoint returned invalid JSON")?;
    let access_token = payload
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .context("OAuth token response is missing access_token")?
        .to_owned();
    let refresh_token = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_owned);
    let expires_at = payload
        .get("expires_in")
        .and_then(Value::as_u64)
        .map(|seconds| now_unix_secs().saturating_add(seconds));
    let scope = payload
        .get("scope")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    Ok(TokenResponse {
        access_token,
        refresh_token,
        expires_at,
        scope,
    })
}

fn revoke_token(
    http: &Client,
    revocation_endpoint: &str,
    client_id: &str,
    client_secret: Option<&str>,
    token: &str,
    token_type_hint: &str,
) -> Result<()> {
    let mut form = vec![
        ("token", token.to_owned()),
        ("token_type_hint", token_type_hint.to_owned()),
        ("client_id", client_id.to_owned()),
    ];
    if let Some(secret) = client_secret {
        form.push(("client_secret", secret.to_owned()));
    }
    let _ = http.post(revocation_endpoint).form(&form).send()?;
    Ok(())
}

fn fetch_json(http: &Client, url: &str) -> Result<Value> {
    let response = http
        .get(url)
        .header(ACCEPT, "application/json")
        .send()
        .with_context(|| format!("could not fetch {url}"))?;
    let status = response.status();
    let body = response
        .text()
        .with_context(|| format!("failed to read response from {url}"))?;
    if !status.is_success() {
        bail!("HTTP {status} from {url}: {body}");
    }
    serde_json::from_str(&body).with_context(|| format!("invalid JSON from {url}"))
}

pub fn extract_resource_metadata_url(header: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let index = lower.find("resource_metadata=")?;
    let rest = header[index + "resource_metadata=".len()..].trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        let url = quoted[..end].trim();
        return (!url.is_empty()).then(|| url.to_owned());
    }
    let end = rest.find([',', ' ', '\t']).unwrap_or(rest.len());
    let url = rest[..end].trim();
    (!url.is_empty()).then(|| url.to_owned())
}

fn read_all_stored_auth() -> Result<BTreeMap<String, StoredAuth>> {
    let path = auth_file_path();
    if !path.is_file() {
        return Ok(BTreeMap::new());
    }
    let contents =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let value: Value = serde_json::from_str(&contents)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    let mut result = BTreeMap::new();
    if let Some(endpoints) = value.get("endpoints").and_then(Value::as_object) {
        for (key, entry) in endpoints {
            if let Some(stored) = StoredAuth::from_value(entry) {
                result.insert(normalize_endpoint(key), stored);
            }
        }
    }
    Ok(result)
}

fn write_all_stored_auth(entries: &BTreeMap<String, StoredAuth>) -> Result<()> {
    let path = auth_file_path();
    if entries.is_empty() {
        match fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error).with_context(|| format!("failed to remove {}", path.display()));
            }
        }
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create state directory {}", parent.display()))?;
    }
    let mut endpoints = Map::new();
    for (key, value) in entries {
        endpoints.insert(key.clone(), value.to_value());
    }
    let rendered = serde_json::to_string_pretty(&json!({ "endpoints": endpoints }))
        .context("failed to serialize Paper auth state")?;

    fs::write(&path, format!("{rendered}\n"))
        .with_context(|| format!("failed to write {}", path.display()))?;
    restrict_file_permissions(&path);
    Ok(())
}

#[cfg(unix)]
fn restrict_file_permissions(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_file_permissions(_path: &std::path::Path) {}

pub fn read_stored_auth(endpoint: &str) -> Result<Option<StoredAuth>> {
    let normalized = normalize_endpoint(endpoint);
    Ok(read_all_stored_auth()?.remove(&normalized))
}

pub fn write_stored_auth(auth: &StoredAuth) -> Result<()> {
    let mut entries = read_all_stored_auth()?;
    entries.insert(normalize_endpoint(&auth.endpoint), auth.clone());
    write_all_stored_auth(&entries)
}

pub fn remove_stored_auth(endpoint: &str) -> Result<Option<StoredAuth>> {
    let mut entries = read_all_stored_auth()?;
    let removed = entries.remove(&normalize_endpoint(endpoint));
    write_all_stored_auth(&entries)?;
    Ok(removed)
}

fn open_in_browser(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut cmd = Command::new("open");
        cmd.arg(url);
        cmd
    };

    #[cfg(target_os = "windows")]
    let mut command = {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "start", "", url]);
        cmd
    };

    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(url);
        cmd
    };

    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to launch browser command")?;
    Ok(())
}

fn generate_random_token(num_bytes: usize) -> Result<String> {
    let mut bytes = vec![0u8; num_bytes];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| anyhow!("failed to generate random OAuth bytes: {error}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn pkce_s256(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(sha256(verifier.as_bytes()))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Pure-Rust FIPS 180-4 SHA-256 for PKCE S256 without adding extra crate dependencies.
fn sha256(input: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((input.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut digest = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        digest[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::tests::ENV_LOCK as AUTH_ENV_LOCK;
    use tempfile::tempdir;

    struct EnvGuard {
        key: &'static str,
        previous: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = env::var(key).ok();
            unsafe { env::set_var(key, value) };
            Self { key, previous }
        }

        fn unset(key: &'static str) -> Self {
            let previous = env::var(key).ok();
            unsafe { env::remove_var(key) };
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            if let Some(previous) = &self.previous {
                unsafe { env::set_var(self.key, previous) };
            } else {
                unsafe { env::remove_var(self.key) };
            }
        }
    }

    #[test]
    fn pkce_s256_matches_rfc_7636_test_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_s256(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn extracts_resource_metadata_from_www_authenticate() {
        let header = r#"Bearer error="unauthorized", error_description="Authorization needed", resource_metadata="https://mcp.paper.design/.well-known/oauth-protected-resource""#;
        assert_eq!(
            extract_resource_metadata_url(header).as_deref(),
            Some("https://mcp.paper.design/.well-known/oauth-protected-resource")
        );
    }

    #[test]
    fn stores_reads_and_removes_endpoint_credentials() {
        let _lock = AUTH_ENV_LOCK.lock().unwrap();
        let directory = tempdir().unwrap();
        let _state = EnvGuard::set("PAPER_STATE_DIR", directory.path().to_str().unwrap());
        let _token = EnvGuard::unset("PAPER_TOKEN");

        let stored = StoredAuth {
            endpoint: "https://mcp.paper.design/".into(),
            resource: "https://mcp.paper.design".into(),
            issuer: Some("https://login.paper.design".into()),
            token_endpoint: "https://login.paper.design/oauth2/token".into(),
            revocation_endpoint: Some("https://login.paper.design/oauth2/revoke".into()),
            client_id: "client-1".into(),
            client_secret: None,
            access_token: "secret-access".into(),
            refresh_token: Some("secret-refresh".into()),
            expires_at: Some(now_unix_secs() + 3600),
            scope: Some("openid profile email offline_access".into()),
        };

        write_stored_auth(&stored).unwrap();
        let loaded = read_stored_auth("https://mcp.paper.design")
            .unwrap()
            .expect("credential should be stored");
        assert_eq!(loaded.access_token, "secret-access");
        assert_eq!(loaded.client_id, "client-1");

        // Localhost endpoint never receives the remote token.
        assert!(
            read_stored_auth("http://127.0.0.1:29979/mcp")
                .unwrap()
                .is_none()
        );

        let status = auth_status("https://mcp.paper.design");
        assert_eq!(status["authenticated"], true);
        assert_eq!(status["source"], "stored");
        assert!(!status.to_string().contains("secret-access"));

        let removed = remove_stored_auth("https://mcp.paper.design").unwrap();
        assert!(removed.is_some());
        assert!(!auth_file_path().exists());
    }

    #[test]
    fn callback_listener_accepts_matching_state_and_ignores_favicon() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let client_thread = thread::spawn(move || {
            let mut fav = TcpStream::connect(("127.0.0.1", port)).unwrap();
            fav.write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .unwrap();
            let mut buf = Vec::new();
            let _ = fav.read_to_end(&mut buf);

            let mut cb = TcpStream::connect(("127.0.0.1", port)).unwrap();
            cb.write_all(
                b"GET /callback?code=auth-code-123&state=expected-state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            )
            .unwrap();
            let mut resp = String::new();
            let _ = cb.read_to_string(&mut resp);
            assert!(resp.contains("200 OK"));
        });

        let code =
            wait_for_oauth_callback(&listener, "expected-state", Duration::from_secs(5)).unwrap();
        client_thread.join().unwrap();
        assert_eq!(code, "auth-code-123");
    }

    #[test]
    fn detects_local_vs_remote_endpoints() {
        assert!(is_local_endpoint("http://127.0.0.1:29979/mcp"));
        assert!(is_local_endpoint("http://localhost:29979/mcp"));
        assert!(!is_local_endpoint("https://mcp.paper.design"));
    }

    #[test]
    fn refreshes_expiring_stored_token_automatically() {
        let _lock = AUTH_ENV_LOCK.lock().unwrap();
        let directory = tempdir().unwrap();
        let _state = EnvGuard::set("PAPER_STATE_DIR", directory.path().to_str().unwrap());
        let _token = EnvGuard::unset("PAPER_TOKEN");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("grant_type=refresh_token"));
            assert!(req.contains("refresh_token=old-refresh"));
            let body = json!({
                "access_token": "new-access",
                "refresh_token": "new-refresh",
                "expires_in": 3600
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let endpoint = "https://mcp.paper.design";
        write_stored_auth(&StoredAuth {
            endpoint: endpoint.into(),
            resource: endpoint.into(),
            issuer: Some("https://login.paper.design".into()),
            token_endpoint: format!("http://{addr}/oauth2/token"),
            revocation_endpoint: None,
            client_id: "client-1".into(),
            client_secret: None,
            access_token: "stale-access".into(),
            refresh_token: Some("old-refresh".into()),
            expires_at: Some(now_unix_secs().saturating_sub(10)),
            scope: Some("openid offline_access".into()),
        })
        .unwrap();

        let token = resolve_bearer_token(endpoint, Duration::from_secs(5))
            .unwrap()
            .expect("should return refreshed token");
        assert_eq!(token, "new-access");

        let persisted = read_stored_auth(endpoint).unwrap().unwrap();
        assert_eq!(persisted.access_token, "new-access");
        assert_eq!(persisted.refresh_token.as_deref(), Some("new-refresh"));
        server.join().unwrap();
    }
}
