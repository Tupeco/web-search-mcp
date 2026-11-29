//! Server configuration, loaded from a TOML file.

use crate::extract::Extract;
use crate::policy::{RuleSet, parse_target_url};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct Limits {
    pub timeout_ms: u64,
    pub max_download_bytes: usize,
    pub max_request_body_bytes: usize,
    pub max_redirects: usize,
    pub default_output_chars: usize,
    pub max_output_chars: usize,
    pub jq_timeout_ms: u64,
    pub jq_max_memory_bytes: u64,
    pub max_concurrent_jq: usize,
}

/// Saved http_get arguments, selected with the `preset` argument.
#[derive(Debug)]
pub struct Preset {
    pub name: String,
    pub description: Option<String>,
    pub url: String,
    pub extract: Option<Extract>,
    pub jq: Option<String>,
}

#[derive(Debug)]
pub struct Client {
    pub name: String,
    pub token_hash: Option<[u8; 32]>,
    /// Lower-cased emails that may sign in through OAuth as this client.
    pub users: Vec<String>,
    pub rules: Arc<RuleSet>,
}

/// Sign-in through an upstream OpenID Connect provider (see oauth.rs).
#[derive(Debug)]
pub struct OAuth {
    /// External base URL of the server, without a trailing slash.
    pub public_url: String,
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    pub signing_key: Vec<u8>,
    pub redirect_uris: Vec<String>,
}

#[derive(Debug)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub allow_token_in_url: bool,
    pub allow_private_networks: bool,
    pub allowed_origins: Vec<String>,
    pub user_agent: String,
    pub limits: Limits,
    pub clients: Vec<Client>,
    pub presets: Vec<Preset>,
    pub oauth: Option<OAuth>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    listen: RawListen,
    path: Option<String>,
    #[serde(default)]
    allow_token_in_url: bool,
    #[serde(default)]
    allow_private_networks: bool,
    #[serde(default)]
    allowed_origins: Vec<String>,
    user_agent: Option<String>,
    #[serde(default)]
    limits: RawLimits,
    #[serde(default)]
    clients: Vec<RawClient>,
    #[serde(default)]
    presets: BTreeMap<String, RawPreset>,
    oauth: Option<RawOAuth>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOAuth {
    public_url: String,
    issuer: String,
    client_id: String,
    client_secret: String,
    signing_secret: String,
    redirect_uris: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPreset {
    description: Option<String>,
    url: String,
    extract: Option<String>,
    jq: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawListen {
    host: Option<String>,
    port: Option<u16>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawLimits {
    timeout_ms: Option<u64>,
    max_download_bytes: Option<usize>,
    max_request_body_bytes: Option<usize>,
    max_redirects: Option<usize>,
    default_output_chars: Option<usize>,
    max_output_chars: Option<usize>,
    jq_timeout_ms: Option<u64>,
    jq_max_memory_bytes: Option<u64>,
    max_concurrent_jq: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawClient {
    name: String,
    token_sha256: Option<String>,
    #[serde(default)]
    users: Vec<String>,
    #[serde(default)]
    allow: BTreeMap<String, Vec<String>>,
}

fn positive<T: PartialOrd + Default + Copy>(value: Option<T>, default: T, name: &str) -> Result<T, String> {
    match value {
        Some(v) if v <= T::default() => Err(format!("limits.{name} must be greater than zero")),
        Some(v) => Ok(v),
        None => Ok(default),
    }
}

fn parse_hex32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn hash_token(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// Generates a 256-bit client token, returned as (token, sha256 hex).
pub fn generate_token() -> std::io::Result<(String, String)> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let token = to_hex(&bytes);
    let digest = to_hex(&hash_token(&token));
    Ok((token, digest))
}

impl Config {
    pub fn load(path: &str) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
        Config::from_toml(&text)
    }

    pub fn from_toml(text: &str) -> Result<Config, String> {
        let raw: RawConfig = toml::from_str(text).map_err(|e| format!("invalid config: {e}"))?;
        let fail = |message: String| format!("invalid config: {message}");

        let path = raw.path.unwrap_or_else(|| "/mcp".into());
        if !path.starts_with('/') || path.len() < 2 || path.ends_with('/') {
            return Err(fail("path must start with \"/\" and not end with \"/\"".into()));
        }

        let l = raw.limits;
        let limits = Limits {
            timeout_ms: positive(l.timeout_ms, 30_000, "timeout_ms").map_err(fail)?,
            max_download_bytes: positive(l.max_download_bytes, 5_000_000, "max_download_bytes").map_err(fail)?,
            max_request_body_bytes: positive(l.max_request_body_bytes, 1_000_000, "max_request_body_bytes")
                .map_err(fail)?,
            max_redirects: l.max_redirects.unwrap_or(5),
            default_output_chars: positive(l.default_output_chars, 40_000, "default_output_chars").map_err(fail)?,
            max_output_chars: positive(l.max_output_chars, 200_000, "max_output_chars").map_err(fail)?,
            jq_timeout_ms: positive(l.jq_timeout_ms, 2_000, "jq_timeout_ms").map_err(fail)?,
            jq_max_memory_bytes: positive(l.jq_max_memory_bytes, 256 << 20, "jq_max_memory_bytes").map_err(fail)?,
            max_concurrent_jq: positive(l.max_concurrent_jq, 2, "max_concurrent_jq").map_err(fail)?,
        };
        if limits.jq_max_memory_bytes < 32 << 20 {
            return Err(fail("limits.jq_max_memory_bytes must be at least 33554432 (32 MB)".into()));
        }
        if limits.default_output_chars > limits.max_output_chars {
            return Err(fail("limits.default_output_chars exceeds limits.max_output_chars".into()));
        }

        if raw.clients.is_empty() {
            return Err(fail("at least one [[clients]] entry is required".into()));
        }
        let mut names = HashSet::new();
        let mut hashes = HashSet::new();
        let mut emails = HashSet::new();
        let mut clients = Vec::new();
        for (i, c) in raw.clients.into_iter().enumerate() {
            let context = format!("clients[{i}]");
            if c.name.is_empty() {
                return Err(fail(format!("{context}.name must not be empty")));
            }
            if !names.insert(c.name.clone()) {
                return Err(fail(format!("duplicate client name \"{}\"", c.name)));
            }
            let token_hash = match &c.token_sha256 {
                None => None,
                Some(text) => Some(parse_hex32(text).ok_or_else(|| {
                    fail(format!(
                        "{context}.token_sha256 must be a 64-character hex SHA-256 digest (run `web-search-mcp gen-token`)"
                    ))
                })?),
            };
            if token_hash.is_some_and(|hash| !hashes.insert(hash)) {
                return Err(fail(format!("{context} reuses another client's token")));
            }
            if token_hash.is_none() && c.users.is_empty() {
                return Err(fail(format!("{context} needs token_sha256, users, or both")));
            }
            let users: Vec<String> = c.users.iter().map(|u| u.trim().to_lowercase()).collect();
            for user in &users {
                if !user.contains('@') {
                    return Err(fail(format!("{context}.users: {user:?} is not an email address")));
                }
                if !emails.insert(user.clone()) {
                    return Err(fail(format!("user {user:?} is listed in more than one client")));
                }
            }
            if let Some(key) = ["name", "token_sha256", "users"].into_iter().find(|k| c.allow.contains_key(*k)) {
                return Err(fail(format!(
                    "{context}: move `{key}` above [clients.allow]; keys after a table header belong to that table"
                )));
            }
            let rules =
                RuleSet::compile(c.allow.iter().map(|(m, p)| (m.as_str(), p.as_slice())), &format!("{context}.allow"))
                    .map_err(fail)?;
            clients.push(Client { name: c.name, token_hash, users, rules: Arc::new(rules) });
        }

        let mut presets = Vec::new();
        for (name, p) in raw.presets {
            let context = format!("presets.{name}");
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                return Err(fail(format!("preset name {name:?} may only contain letters, digits, \"_\" and \"-\"")));
            }
            parse_target_url(&p.url).map_err(|e| fail(format!("{context}.url: {e}")))?;
            let extract =
                p.extract.as_deref().map(Extract::parse).transpose().map_err(|e| fail(format!("{context}: {e}")))?;
            if let Some(code) = &p.jq {
                crate::jq::check_syntax(code).map_err(|e| fail(format!("{context}.jq: {e}")))?;
            }
            presets.push(Preset { name, description: p.description, url: p.url, extract, jq: p.jq });
        }

        let oauth = match raw.oauth {
            None if !emails.is_empty() => {
                return Err(fail("clients with users need an [oauth] section".into()));
            }
            None => None,
            Some(o) => {
                let public_url = o.public_url.trim_end_matches('/').to_string();
                for (key, value) in [("public_url", &public_url), ("issuer", &o.issuer)] {
                    if !url::Url::parse(value).is_ok_and(|u| matches!(u.scheme(), "https" | "http")) {
                        return Err(fail(format!("oauth.{key} must be an http(s) URL")));
                    }
                }
                if o.signing_secret.len() < 32 {
                    return Err(fail(
                        "oauth.signing_secret must be at least 32 characters (run `web-search-mcp gen-token`)".into(),
                    ));
                }
                Some(OAuth {
                    public_url,
                    issuer: o.issuer,
                    client_id: o.client_id,
                    client_secret: o.client_secret,
                    signing_key: o.signing_secret.into_bytes(),
                    redirect_uris: o.redirect_uris.unwrap_or_else(|| {
                        vec![
                            "https://claude.ai/api/mcp/auth_callback".into(),
                            "https://claude.com/api/mcp/auth_callback".into(),
                        ]
                    }),
                })
            }
        };

        Ok(Config {
            host: raw.listen.host.unwrap_or_else(|| "127.0.0.1".into()),
            port: raw.listen.port.unwrap_or(8787),
            path,
            allow_token_in_url: raw.allow_token_in_url,
            allow_private_networks: raw.allow_private_networks,
            allowed_origins: raw.allowed_origins,
            user_agent: raw.user_agent.unwrap_or_else(|| concat!("web-search-mcp/", env!("CARGO_PKG_VERSION")).into()),
            limits,
            clients,
            presets,
            oauth,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Method;

    const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn client(extra: &str) -> String {
        format!("[[clients]]\nname = \"c\"\ntoken_sha256 = \"{HASH}\"\n{extra}\n[clients.allow]\nGET = [\"*\"]\n")
    }

    #[test]
    fn example_config_is_valid_once_filled_in() {
        let example = include_str!("../config.example.toml");
        assert!(Config::from_toml(example).unwrap_err().contains("token_sha256 must be"));
        let filled = example.replace("REPLACE_WITH_token_sha256_FROM_gen-token", HASH);
        let config = Config::from_toml(&filled).unwrap();
        assert_eq!(config.clients[0].rules.get(Method::Get).len(), 1);
        assert!(!config.allow_token_in_url);
        assert!(!config.allow_private_networks);
    }

    #[test]
    fn typos_and_bad_values_are_rejected() {
        let err = |text: String| Config::from_toml(&text).unwrap_err();
        assert!(err(format!("allow_private_network = true\n{}", client(""))).contains("unknown field"));
        assert!(err(format!("[limits]\ntimeout = 5\n{}", client(""))).contains("unknown field"));
        assert!(err(format!("[limits]\ntimeout_ms = 0\n{}", client(""))).contains("greater than zero"));
        assert!(err(client("").replace("\"*\"", "\"example.com\"")).contains("invalid URL pattern"));
        assert!(err(client("").replace("GET", "FETCH")).contains("unknown HTTP method"));
        assert!(err(format!("{}{}", client(""), client("").replace("\"c\"", "\"d\""))).contains("reuses another"));
        assert!(err(String::new()).contains("at least one"));
        assert!(err(format!("[limits]\njq_max_memory_bytes = 1000\n{}", client(""))).contains("at least"));
        assert!(err(client("").replace(&format!("token_sha256 = \"{HASH}\""), "")).contains("needs token_sha256"));
        assert!(err(client("users = [\"a@example.com\"]")).contains("need an [oauth] section"));
        assert!(err(format!("{}users = [\"a@x.y\"]\n", client(""))).contains("move `users` above [clients.allow]"));
    }

    #[test]
    fn oauth_users_are_validated() {
        let oauth = "[oauth]\npublic_url = \"https://h.example/ws/\"\nissuer = \"https://accounts.example\"\n\
                     client_id = \"id\"\nclient_secret = \"s\"\nsigning_secret = \"0123456789abcdef0123456789abcdef\"\n";
        let config = Config::from_toml(&format!("{oauth}{}", client("users = [\" A@Example.com \"]"))).unwrap();
        assert_eq!(config.clients[0].users, ["a@example.com"]);
        let o = config.oauth.unwrap();
        assert_eq!(o.public_url, "https://h.example/ws");
        assert_eq!(o.redirect_uris.len(), 2);
        let err = |text: String| Config::from_toml(&text).unwrap_err();
        assert!(err(format!("{oauth}{}", client("users = [\"nobody\"]"))).contains("not an email"));
        assert!(err(format!("{}{}", oauth.replace("0123456789abcdef0123", ""), client(""))).contains("signing_secret"));
        let two = format!(
            "{oauth}{}{}",
            client("users = [\"a@x.y\"]"),
            client("users = [\"A@x.y\"]").replace("\"c\"", "\"d\"")
        );
        assert!(err(two.replacen(HASH, &"b".repeat(64), 1)).contains("more than one client"));
    }

    #[test]
    fn presets_are_validated() {
        let preset = |body: &str| format!("{}\n[presets.p]\n{body}\n", client(""));
        let config =
            Config::from_toml(&preset("url = \"https://example.com/x\"\nextract = \"json_ld\"\njq = \".[]\"")).unwrap();
        assert_eq!(config.presets[0].name, "p");
        assert_eq!(config.presets[0].extract, Some(Extract::JsonLd));
        let err = |body: &str| Config::from_toml(&preset(body)).unwrap_err();
        assert!(err("url = \"ftp://example.com\"").contains("presets.p.url"));
        assert!(err("url = \"https://example.com\"\nextract = \"html\"").contains("\"extract\" must be"));
        assert!(err("url = \"https://example.com\"\njq = \".[\"").contains("presets.p.jq: jq syntax error"));
        assert!(err("url = \"https://example.com\"\nfilter = \".\"").contains("unknown field"));
        assert!(err("extract = \"json_ld\"").contains("missing field `url`"));
    }

    #[test]
    fn generated_tokens_hash_to_their_digest() {
        let (token, digest) = generate_token().unwrap();
        assert_eq!(token.len(), 64);
        assert_eq!(parse_hex32(&digest), Some(hash_token(&token)));
    }
}
