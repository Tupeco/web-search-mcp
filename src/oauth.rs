//! OAuth 2.1 sign-in for MCP clients such as Claude connectors.
//!
//! The server is its own small authorization server: it hands the login to an
//! upstream OpenID Connect provider, checks the returned email against the
//! `users` of the `[[clients]]` entries, and issues its own tokens. Every token
//! is stateless (JSON claims plus an HMAC-SHA256 tag), so restarts don't sign
//! anyone out. Removing a user from the config revokes their tokens at once,
//! because each use looks the user up again.

use crate::config::{Client, Config, OAuth, to_hex};
use crate::log::Logger;
use axum::body::{Body, to_bytes};
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

const ACCESS_TTL: u64 = 3600;
// Rotated on every refresh, so a job that runs at least this often stays signed in.
const REFRESH_TTL: u64 = 90 * 86_400;
const CODE_TTL: u64 = 120;
const LOGIN_TTL: u64 = 600;

pub fn is_oauth_path(path: &str) -> bool {
    path.starts_with("/.well-known/oauth-")
        || path.starts_with("/.well-known/openid-configuration")
        || path.starts_with("/oauth/")
}

/// The `WWW-Authenticate` value that points MCP clients to the sign-in metadata.
pub fn www_authenticate(oauth: &OAuth) -> HeaderValue {
    let value = format!("Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"", oauth.public_url);
    HeaderValue::from_str(&value).unwrap_or(HeaderValue::from_static("Bearer"))
}

/// The client an access token signs in as, if the token is valid and its user still listed.
pub fn authenticate<'a>(config: &'a Config, oauth: &OAuth, token: &str) -> Option<&'a Client> {
    let claims = verify(&oauth.signing_key, token, "access")?;
    client_for(config, claims["u"].as_str()?)
}

fn client_for<'a>(config: &'a Config, email: &str) -> Option<&'a Client> {
    config.clients.iter().find(|c| c.users.iter().any(|u| u == email))
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn mac(key: &[u8], data: &[u8]) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac
}

/// `hex(claims JSON) . hex(HMAC)`, with the token kind and expiry inside the claims.
fn sign(key: &[u8], kind: &str, ttl: u64, mut claims: Value) -> String {
    claims["k"] = json!(kind);
    claims["exp"] = json!(now() + ttl);
    let payload = to_hex(claims.to_string().as_bytes());
    let tag = to_hex(&mac(key, payload.as_bytes()).finalize().into_bytes());
    format!("{payload}.{tag}")
}

fn verify(key: &[u8], token: &str, kind: &str) -> Option<Value> {
    let (payload, tag) = token.split_once('.')?;
    mac(key, payload.as_bytes()).verify_slice(&from_hex(tag)?).ok()?;
    let claims: Value = serde_json::from_slice(&from_hex(payload)?).ok()?;
    (claims["k"] == kind && claims["exp"].as_u64()? > now()).then_some(claims)
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 || !text.is_ascii() {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok()).collect()
}

/// Unpadded base64url, as PKCE S256 uses it.
fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |acc, (i, &b)| acc | u32::from(b) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char);
        }
    }
    out
}

fn json_response(status: StatusCode, body: &Value) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, "no-store")], body.to_string())
        .into_response()
}

fn oauth_error(error: &str, description: &str) -> Response {
    json_response(StatusCode::BAD_REQUEST, &json!({"error": error, "error_description": description}))
}

fn text(status: StatusCode, message: String) -> Response {
    (status, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], message).into_response()
}

fn redirect(location: &str) -> Response {
    match HeaderValue::from_str(location) {
        Ok(value) => (StatusCode::FOUND, [(header::LOCATION, value)]).into_response(),
        Err(_) => text(StatusCode::BAD_GATEWAY, "invalid redirect URL\n".into()),
    }
}

pub async fn handle(
    config: &Config,
    oauth: &OAuth,
    http: &reqwest::Client,
    log: &Logger,
    parts: Parts,
    body: Body,
) -> Response {
    let path = parts.uri.path();
    let query: HashMap<String, String> =
        url::form_urlencoded::parse(parts.uri.query().unwrap_or("").as_bytes()).into_owned().collect();
    let base = &oauth.public_url;
    match (&parts.method, path) {
        (&Method::GET, p) if p.starts_with("/.well-known/oauth-protected-resource") => json_response(
            StatusCode::OK,
            &json!({
                "resource": format!("{base}{}", config.path),
                "authorization_servers": [base],
                "bearer_methods_supported": ["header"],
            }),
        ),
        (&Method::GET, p) if p.starts_with("/.well-known/") => json_response(
            StatusCode::OK,
            &json!({
                "issuer": base,
                "authorization_endpoint": format!("{base}/oauth/authorize"),
                "token_endpoint": format!("{base}/oauth/token"),
                "registration_endpoint": format!("{base}/oauth/register"),
                "response_types_supported": ["code"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
                "code_challenge_methods_supported": ["S256"],
                "token_endpoint_auth_methods_supported": ["none"],
            }),
        ),
        (&Method::POST, "/oauth/register") => register(oauth, body).await,
        (&Method::GET, "/oauth/authorize") => authorize(oauth, http, &query).await,
        (&Method::GET, "/oauth/callback") => callback(config, oauth, http, log, &query).await,
        (&Method::POST, "/oauth/token") => token(config, oauth, log, body).await,
        _ => text(StatusCode::NOT_FOUND, "not found\n".into()),
    }
}

/// Dynamic client registration. The client ID isn't checked later; what keeps
/// codes from leaking is that only the configured redirect URIs are accepted.
async fn register(oauth: &OAuth, body: Body) -> Response {
    let Ok(bytes) = to_bytes(body, 65_536).await else { return oauth_error("invalid_client_metadata", "too large") };
    let Ok(request) = serde_json::from_slice::<Value>(&bytes) else {
        return oauth_error("invalid_client_metadata", "body must be JSON");
    };
    let uris: Vec<&str> = request["redirect_uris"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if uris.is_empty() || !uris.iter().all(|u| oauth.redirect_uris.iter().any(|a| a == u)) {
        return oauth_error("invalid_redirect_uri", "redirect URI not in oauth.redirect_uris");
    }
    json_response(
        StatusCode::CREATED,
        &json!({
            "client_id": "mcp-client",
            "redirect_uris": uris,
            "token_endpoint_auth_method": "none",
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
        }),
    )
}

/// The upstream provider's OpenID configuration, fetched per sign-in (they're rare).
async fn discover(oauth: &OAuth, http: &reqwest::Client) -> Result<Value, String> {
    let url = format!("{}/.well-known/openid-configuration", oauth.issuer.trim_end_matches('/'));
    let doc = get_json(http.get(&url)).await?;
    if doc["issuer"].as_str().map(|i| i.trim_end_matches('/')) != Some(oauth.issuer.trim_end_matches('/')) {
        return Err("the provider's discovery document names a different issuer".into());
    }
    Ok(doc)
}

async fn get_json(request: reqwest::RequestBuilder) -> Result<Value, String> {
    let response = request.send().await.map_err(|e| format!("provider unreachable: {e}"))?;
    let status = response.status();
    let bytes = response.bytes().await.map_err(|e| format!("provider response failed: {e}"))?;
    if !status.is_success() {
        return Err(format!("provider answered {status}"));
    }
    serde_json::from_slice(&bytes).map_err(|_| "provider sent invalid JSON".into())
}

fn endpoint<'a>(doc: &'a Value, key: &str) -> Result<&'a str, String> {
    doc[key].as_str().ok_or_else(|| format!("the provider's discovery document has no {key}"))
}

async fn authorize(oauth: &OAuth, http: &reqwest::Client, query: &HashMap<String, String>) -> Response {
    let param = |key: &str| query.get(key).map(String::as_str).unwrap_or("");
    let redirect_uri = param("redirect_uri");
    if !oauth.redirect_uris.iter().any(|u| u == redirect_uri) {
        return text(StatusCode::BAD_REQUEST, format!("redirect_uri {redirect_uri:?} is not in oauth.redirect_uris\n"));
    }
    if param("response_type") != "code"
        || param("code_challenge_method") != "S256"
        || param("code_challenge").is_empty()
    {
        return text(StatusCode::BAD_REQUEST, "expected response_type=code with an S256 code_challenge\n".into());
    }
    let doc = match discover(oauth, http).await {
        Ok(doc) => doc,
        Err(e) => return text(StatusCode::BAD_GATEWAY, format!("{e}\n")),
    };
    let mut upstream = match endpoint(&doc, "authorization_endpoint").map(url::Url::parse) {
        Ok(Ok(url)) => url,
        Ok(Err(e)) => return text(StatusCode::BAD_GATEWAY, format!("bad authorization_endpoint: {e}\n")),
        Err(e) => return text(StatusCode::BAD_GATEWAY, format!("{e}\n")),
    };
    let state = sign(
        &oauth.signing_key,
        "login",
        LOGIN_TTL,
        json!({"ru": redirect_uri, "st": param("state"), "cc": param("code_challenge")}),
    );
    upstream
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &oauth.client_id)
        .append_pair("redirect_uri", &format!("{}/oauth/callback", oauth.public_url))
        .append_pair("scope", "openid email")
        .append_pair("state", &state);
    redirect(upstream.as_str())
}

async fn callback(
    config: &Config,
    oauth: &OAuth,
    http: &reqwest::Client,
    log: &Logger,
    query: &HashMap<String, String>,
) -> Response {
    let Some(login) = query.get("state").and_then(|s| verify(&oauth.signing_key, s, "login")) else {
        return text(StatusCode::BAD_REQUEST, "sign-in expired or invalid; start again from the MCP client\n".into());
    };
    if let Some(error) = query.get("error") {
        return text(StatusCode::FORBIDDEN, format!("the identity provider refused the sign-in: {error}\n"));
    }
    let email = match upstream_email(oauth, http, query.get("code").map(String::as_str).unwrap_or("")).await {
        Ok(email) => email,
        Err(e) => {
            log(json!({"event": "login_failed", "reason": e}));
            return text(StatusCode::BAD_GATEWAY, format!("sign-in failed: {e}\n"));
        }
    };
    let Some(client) = client_for(config, &email) else {
        log(json!({"event": "rejected", "reason": "user not in any client's users", "user": email}));
        return text(StatusCode::FORBIDDEN, format!("{email} is not allowed to use this server\n"));
    };
    log(json!({"event": "login", "client": client.name}));
    let code = sign(&oauth.signing_key, "code", CODE_TTL, json!({"u": email, "ru": login["ru"], "cc": login["cc"]}));
    let Ok(mut target) = url::Url::parse(login["ru"].as_str().unwrap_or("")) else {
        return text(StatusCode::BAD_REQUEST, "invalid redirect_uri\n".into());
    };
    target
        .query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", login["st"].as_str().unwrap_or(""))
        .append_pair("iss", &oauth.public_url);
    redirect(target.as_str())
}

/// Exchanges the upstream code and returns the user's verified, lower-cased email.
async fn upstream_email(oauth: &OAuth, http: &reqwest::Client, code: &str) -> Result<String, String> {
    let doc = discover(oauth, http).await?;
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", code)
        .append_pair("redirect_uri", &format!("{}/oauth/callback", oauth.public_url))
        .append_pair("client_id", &oauth.client_id)
        .append_pair("client_secret", &oauth.client_secret)
        .finish();
    let tokens = get_json(
        http.post(endpoint(&doc, "token_endpoint")?)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::ACCEPT, "application/json")
            .body(form),
    )
    .await?;
    let access_token = tokens["access_token"].as_str().ok_or("the provider returned no access_token")?;
    let info = get_json(http.get(endpoint(&doc, "userinfo_endpoint")?).bearer_auth(access_token)).await?;
    // An unverified email could belong to anyone who typed it in at the provider.
    if info["email_verified"] != json!(true) && info["email_verified"] != json!("true") {
        return Err("the provider did not report a verified email".into());
    }
    Ok(info["email"].as_str().ok_or("the provider returned no email")?.to_lowercase())
}

async fn token(config: &Config, oauth: &OAuth, log: &Logger, body: Body) -> Response {
    let Ok(bytes) = to_bytes(body, 65_536).await else { return oauth_error("invalid_request", "too large") };
    let form: HashMap<String, String> = url::form_urlencoded::parse(&bytes).into_owned().collect();
    let param = |key: &str| form.get(key).map(String::as_str).unwrap_or("");
    let key = &oauth.signing_key;
    let email = match param("grant_type") {
        // shortcut: codes aren't single-use (no server state); PKCE and the 2-minute expiry cover a leaked code.
        "authorization_code" => match verify(key, param("code"), "code") {
            Some(c)
                if c["ru"] == param("redirect_uri")
                    && c["cc"] == base64url(&Sha256::digest(param("code_verifier").as_bytes())) =>
            {
                c["u"].as_str().unwrap_or("").to_string()
            }
            _ => return oauth_error("invalid_grant", "invalid, expired or mismatched code"),
        },
        "refresh_token" => match verify(key, param("refresh_token"), "refresh") {
            Some(c) => c["u"].as_str().unwrap_or("").to_string(),
            None => return oauth_error("invalid_grant", "invalid or expired refresh token"),
        },
        _ => return oauth_error("unsupported_grant_type", "use authorization_code or refresh_token"),
    };
    let Some(client) = client_for(config, &email) else {
        log(json!({"event": "rejected", "reason": "user no longer in any client's users", "user": email}));
        return oauth_error("invalid_grant", "user is no longer allowed");
    };
    log(json!({"event": "token", "client": client.name, "grant": param("grant_type")}));
    json_response(
        StatusCode::OK,
        &json!({
            "access_token": sign(key, "access", ACCESS_TTL, json!({"u": email})),
            "token_type": "Bearer",
            "expires_in": ACCESS_TTL,
            "refresh_token": sign(key, "refresh", REFRESH_TTL, json!({"u": email})),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_rfc_7636() {
        let challenge = base64url(&Sha256::digest(b"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"));
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
    }

    #[test]
    fn tokens_check_kind_key_and_tampering() {
        let token = sign(b"key", "access", 60, json!({"u": "a@x.y"}));
        assert_eq!(verify(b"key", &token, "access").unwrap()["u"], "a@x.y");
        assert!(verify(b"key", &token, "refresh").is_none());
        assert!(verify(b"other", &token, "access").is_none());
        let forged = format!(
            "{}.{}",
            to_hex(br#"{"k":"access","exp":99999999999,"u":"b@x.y"}"#),
            token.split_once('.').unwrap().1
        );
        assert!(verify(b"key", &forged, "access").is_none());
        let mut expired = json!({"u": "a@x.y"});
        expired["k"] = json!("access");
        expired["exp"] = json!(now() - 1);
        let payload = to_hex(expired.to_string().as_bytes());
        let tag = to_hex(&mac(b"key", payload.as_bytes()).finalize().into_bytes());
        assert!(verify(b"key", &format!("{payload}.{tag}"), "access").is_none());
    }
}
