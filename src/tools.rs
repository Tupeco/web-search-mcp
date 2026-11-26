//! One MCP tool per HTTP method, so each can be permitted separately in the
//! client (e.g. "Always allow" for http_get only in a claude.ai connector).

use crate::config::{Config, Limits, Preset};
use crate::extract::{Extract, extract};
use crate::fetch::{FetchError, FetchRequest, FetchResponse, Fetcher};
use crate::html_text::html_to_text;
use crate::jq::{JqRunner, MAX_FILTER_BYTES};
use crate::log::Logger;
use crate::policy::{Method, Pattern, Policy, parse_target_url};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value, json};
use std::time::Instant;
use url::Url;

pub struct ToolContext<'a> {
    pub config: &'a Config,
    pub client_name: &'a str,
    /// Whether the token came in the URL path rather than the Authorization header.
    pub token_in_url: bool,
    pub policy: &'a Policy,
    pub fetcher: &'a Fetcher,
    pub jq: &'a JqRunner,
    pub log: &'a Logger,
}

struct ToolSpec {
    name: &'static str,
    title: &'static str,
    summary: &'static str,
    read_only: bool,
    idempotent: bool,
}

fn spec(method: Method) -> ToolSpec {
    let (name, title, summary, read_only, idempotent) = match method {
        Method::Get => (
            "http_get",
            "HTTP GET",
            "Fetch a URL with an HTTP GET request. Redirects are followed only when the target URL is also allowed.",
            true,
            true,
        ),
        Method::Post => (
            "http_post",
            "HTTP POST",
            "Send an HTTP POST request. Redirects are not followed; a 3xx response is returned as-is.",
            false,
            false,
        ),
        Method::Put => (
            "http_put",
            "HTTP PUT",
            "Send an HTTP PUT request. Redirects are not followed; a 3xx response is returned as-is.",
            false,
            true,
        ),
        Method::Patch => (
            "http_patch",
            "HTTP PATCH",
            "Send an HTTP PATCH request. Redirects are not followed; a 3xx response is returned as-is.",
            false,
            false,
        ),
        Method::Delete => (
            "http_delete",
            "HTTP DELETE",
            "Send an HTTP DELETE request. Redirects are not followed; a 3xx response is returned as-is.",
            false,
            true,
        ),
    };
    ToolSpec { name, title, summary, read_only, idempotent }
}

fn method_for_tool(name: &str) -> Option<Method> {
    Method::ALL.into_iter().find(|m| spec(*m).name == name)
}

fn has_body(method: Method) -> bool {
    method != Method::Get
}

/// Headers the server sets itself; letting the model set them could break framing.
const MANAGED_HEADERS: [&str; 11] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "proxy-connection",
    "accept-encoding",
    "expect",
];
const SUMMARY_HEADERS: [&str; 4] = ["content-type", "location", "retry-after", "www-authenticate"];

/// Presets whose URL this connection may fetch.
fn usable_presets<'a>(policy: &Policy, config: &'a Config) -> Vec<&'a Preset> {
    config
        .presets
        .iter()
        .filter(|p| parse_target_url(&p.url).is_ok_and(|url| policy.check(Method::Get, &url).is_ok()))
        .collect()
}

fn input_schema(method: Method, limits: &Limits, presets: &[&Preset]) -> Value {
    let mut properties = Map::new();
    let url_description = if method == Method::Get && !presets.is_empty() {
        "Absolute http(s) URL. It must match the allowlist in the tool description. Required unless \"preset\" is given."
    } else {
        "Absolute http(s) URL. It must match the allowlist in the tool description."
    };
    properties.insert("url".into(), json!({"type": "string", "description": url_description}));
    properties.insert("headers".into(), json!({
        "type": "object",
        "additionalProperties": {"type": "string"},
        "description": "Extra request headers. Host, Content-Length, Connection, Transfer-Encoding and Accept-Encoding are set by the server."
    }));
    if has_body(method) {
        properties.insert("body".into(), json!({
            "type": "string",
            "description": "Request body. Without a Content-Type header it is sent as application/json if it is valid JSON, otherwise as text/plain."
        }));
    }
    properties.insert("format".into(), json!({
        "type": "string",
        "enum": ["raw", "text"],
        "default": "raw",
        "description": "\"raw\" returns the body as-is. \"text\" converts an HTML response to readable text with Markdown links; other content types are returned unchanged."
    }));
    properties.insert(
        "max_length".into(),
        json!({
            "type": "integer",
            "minimum": 1,
            "maximum": limits.max_output_chars,
            "default": limits.default_output_chars,
            "description": "Maximum number of characters of the response body to return."
        }),
    );
    properties.insert(
        "offset".into(),
        json!({
            "type": "integer",
            "minimum": 0,
            "default": 0,
            "description": "Character offset into the (converted) body, for reading a long response in chunks."
        }),
    );
    properties.insert(
        "include_headers".into(),
        json!({
            "type": "boolean",
            "default": false,
            "description": "Include all response headers instead of only the most relevant ones."
        }),
    );
    if method == Method::Get {
        properties.insert(
            "follow_redirects".into(),
            json!({
                "type": "boolean",
                "default": true,
                "description": "Follow redirects to allowed URLs."
            }),
        );
        properties.insert(
            "extract".into(),
            json!({
                "type": "string",
                "description": "Return JSON embedded in an HTML page instead of the page: \"next_data\" (Next.js <script id=\"__NEXT_DATA__\">), \"json_ld\" (all <script type=\"application/ld+json\"> blocks as one array, e.g. schema.org JobPosting) or \"script:<css selector>\" (first matching element, e.g. \"script:#__NUXT_DATA__\"). Fails if the target is missing or not valid JSON."
            }),
        );
        properties.insert(
            "jq".into(),
            json!({
                "type": "string",
                "maxLength": MAX_FILTER_BYTES,
                "description": "jq filter applied to the extracted JSON, or to the response body if it is JSON. The result is pretty-printed JSON, and max_length/offset apply to it."
            }),
        );
        let mut preset = json!({
            "type": "string",
            "description": "Name of a server-defined preset that supplies url, extract and jq (see the tool description). Arguments given explicitly override the preset's."
        });
        if !presets.is_empty() {
            preset["enum"] = json!(presets.iter().map(|p| p.name.as_str()).collect::<Vec<_>>());
        }
        properties.insert("preset".into(), preset);
    }
    let required = if method == Method::Get && !presets.is_empty() { json!([]) } else { json!(["url"]) };
    json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false})
}

fn structured_help(limits: &Limits, presets: &[&Preset]) -> String {
    let mut text = format!(
        "Structured data: for pages that embed their data as JSON (Next.js, schema.org JSON-LD, Nuxt...) or JSON APIs, \
         use \"extract\" and/or \"jq\" to get back only the fields you need instead of the whole page. \
         Example: {{\"url\": \"https://example.com/jobs\", \"extract\": \"json_ld\", \
         \"jq\": \"[.[] | select(.[\\\"@type\\\"] == \\\"JobPosting\\\") | {{title, datePosted}}]\"}}. \
         To explore unknown data first, try jq filters like \"keys\", \"paths(type == \\\"array\\\") | map(tostring) | join(\\\".\\\")\" \
         or \"[.. | objects | select(has(\\\"title\\\"))] | length\". jq filters run with a {} ms time limit and have no access \
         to files, the network or the environment. A page that only shows \"Loading...\" and embeds no JSON is rendered in \
         the browser; fetch the JSON API it calls instead.",
        limits.jq_timeout_ms
    );
    if !presets.is_empty() {
        text.push_str("\n\nPresets (call with {\"preset\": \"<name>\"}):");
        for preset in presets {
            let about = preset.description.clone().unwrap_or_else(|| preset.url.clone());
            text.push_str(&format!("\n- {}: {about}", preset.name));
        }
    }
    text
}

const INFO_TOOL: &str = "allowlist_info";

fn info_tool() -> Value {
    json!({
        "name": INFO_TOOL,
        "title": "Allowlist info",
        "description": "Show which URLs each HTTP method may access, where those allowlists are defined \
            (the server's config.toml or the connector URL) and how to change them. Makes no web requests.",
        "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
        "annotations": {
            "title": "Allowlist info",
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false,
        },
    })
}

fn allowlist_info(ctx: &ToolContext<'_>) -> String {
    let name = ctx.client_name;
    let list = |patterns: &[Pattern]| patterns.iter().map(|p| format!("    - {}", p.source())).collect::<Vec<_>>();
    let mut out = vec![
        format!("Allowlists for client \"{name}\"."),
        String::new(),
        "Where they are defined:".to_owned(),
        format!(
            "- Server allowlist: config.toml on the server, under [clients.allow] in the [[clients]] entry \
             named \"{name}\". Restart the server after changing it."
        ),
        "- Connector allowlist (optional): allow_get, allow_post, allow_put, allow_patch and allow_delete \
         parameters in the connector URL (one percent-encoded pattern each), or X-Allow-<Method> request headers. \
         When present, it can only narrow the server allowlist, and methods it doesn't list are disabled."
            .to_owned(),
        "A URL is allowed only if it matches both lists (the connector list only when present). \
         \"*\" matches any characters."
            .to_owned(),
    ];
    for method in Method::ALL {
        let server = ctx.policy.server_patterns(method);
        let client = ctx.policy.client_patterns(method);
        let status = if ctx.policy.allows(method) {
            "enabled".to_owned()
        } else if server.is_empty() {
            "disabled (no patterns in config.toml)".to_owned()
        } else {
            format!("disabled (the connector allowlist has no {} patterns)", method.param_name())
        };
        out.push(String::new());
        out.push(format!("{method} ({}): {status}", spec(method).name));
        if server.is_empty() {
            out.push("  Server allowlist: none".to_owned());
        } else {
            out.push("  Server allowlist:".to_owned());
            out.extend(list(server));
        }
        match client {
            None => out.push("  Connector allowlist: not set".to_owned()),
            Some([]) => out.push("  Connector allowlist: none".to_owned()),
            Some(patterns) => {
                out.push("  Connector allowlist:".to_owned());
                out.extend(list(patterns));
            }
        }
    }
    let limits = &ctx.config.limits;
    out.push(String::new());
    out.push(format!(
        "Other server settings (config.toml): requests to private networks are {}; timeout {} ms; \
         maximum download {} bytes; at most {} redirects (GET only).",
        if ctx.config.allow_private_networks { "allowed" } else { "blocked" },
        limits.timeout_ms,
        limits.max_download_bytes,
        limits.max_redirects,
    ));
    out.push(format!(
        "jq filters (http_get \"jq\"): time limit {} ms, memory limit {} MB, at most {} at a time.",
        limits.jq_timeout_ms,
        limits.jq_max_memory_bytes >> 20,
        limits.max_concurrent_jq,
    ));
    let presets = usable_presets(ctx.policy, ctx.config);
    if !presets.is_empty() {
        let names: Vec<&str> = presets.iter().map(|p| p.name.as_str()).collect();
        out.push(format!(
            "Presets (http_get \"preset\", defined in config.toml [presets.<name>]): {}.",
            names.join(", ")
        ));
    }
    out.push(format!(
        "This connection sent its token {}.",
        if ctx.token_in_url { "in the URL path" } else { "in the Authorization header" }
    ));
    out.join("\n")
}

pub fn list_tools(policy: &Policy, config: &Config) -> Vec<Value> {
    let limits = &config.limits;
    let presets = usable_presets(policy, config);
    let mut tools: Vec<Value> = policy
        .methods()
        .into_iter()
        .map(|method| {
            let s = spec(method);
            let mut description = format!("{}\n\n{}", s.summary, policy.describe(method));
            if method == Method::Get {
                description.push_str("\n\n");
                description.push_str(&structured_help(limits, &presets));
            }
            json!({
                "name": s.name,
                "title": s.title,
                "description": description,
                "inputSchema": input_schema(method, limits, &presets),
                "annotations": {
                    "title": s.title,
                    "readOnlyHint": s.read_only,
                    "destructiveHint": !s.read_only,
                    "idempotentHint": s.idempotent,
                    "openWorldHint": true,
                },
            })
        })
        .collect();
    tools.push(info_tool());
    tools
}

struct Args {
    url: String,
    headers: HeaderMap,
    body: Option<String>,
    text_format: bool,
    max_length: usize,
    offset: usize,
    include_headers: bool,
    follow_redirects: bool,
    extract: Option<Extract>,
    jq: Option<String>,
}

impl Args {
    fn structured(&self) -> bool {
        self.extract.is_some() || self.jq.is_some()
    }
}

fn validate(method: Method, args: &Value, policy: &Policy, config: &Config) -> Result<Args, String> {
    let limits = &config.limits;
    let Value::Object(raw) = args else { return Err("arguments must be an object".into()) };
    // Explicit nulls count as omitted.
    let args: Map<String, Value> =
        raw.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())).collect();
    let schema = input_schema(method, limits, &[]);
    let known = schema["properties"].as_object().expect("schema has properties");
    if let Some(unknown) = args.keys().find(|k| !known.contains_key(*k)) {
        return Err(format!("unknown argument \"{unknown}\""));
    }
    let string = |name: &str| match args.get(name) {
        None => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
        Some(_) => Err(format!("\"{name}\" must be a non-empty string")),
    };

    let preset = match string("preset")? {
        None => None,
        Some(name) => {
            let presets = usable_presets(policy, config);
            match presets.iter().find(|p| p.name == name) {
                Some(preset) => Some(*preset),
                None if presets.is_empty() => {
                    return Err(format!("unknown preset \"{name}\"; no presets are available"));
                }
                None => {
                    let names: Vec<&str> = presets.iter().map(|p| p.name.as_str()).collect();
                    return Err(format!("unknown preset \"{name}\"; available: {}", names.join(", ")));
                }
            }
        }
    };
    let url = match (string("url")?, preset) {
        (Some(url), _) => url,
        (None, Some(preset)) => preset.url.clone(),
        (None, None) => return Err("\"url\" must be a non-empty string".into()),
    };
    let extract = match string("extract")? {
        Some(text) => Some(Extract::parse(&text)?),
        None => preset.and_then(|p| p.extract.clone()),
    };
    let jq = match string("jq")? {
        Some(filter) if filter.len() > MAX_FILTER_BYTES => {
            return Err(format!("\"jq\" is longer than {MAX_FILTER_BYTES} bytes"));
        }
        Some(filter) => Some(filter),
        None => preset.and_then(|p| p.jq.clone()),
    };

    let mut headers = HeaderMap::new();
    match args.get("headers") {
        None => {}
        Some(Value::Object(map)) => {
            for (name, value) in map {
                let header =
                    HeaderName::from_bytes(name.as_bytes()).map_err(|_| format!("invalid header name \"{name}\""))?;
                if MANAGED_HEADERS.contains(&header.as_str()) {
                    return Err(format!("header \"{name}\" is set by the server and cannot be overridden"));
                }
                let value = value
                    .as_str()
                    .and_then(|v| HeaderValue::from_bytes(v.as_bytes()).ok())
                    .ok_or_else(|| format!("header \"{name}\" must be a single-line string"))?;
                headers.append(header, value);
            }
        }
        Some(_) => return Err("\"headers\" must be an object".into()),
    }

    let body = match args.get("body") {
        None => None,
        Some(Value::String(s)) if s.len() > limits.max_request_body_bytes => {
            return Err(format!("\"body\" exceeds the server limit of {} bytes", limits.max_request_body_bytes));
        }
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err("\"body\" must be a string".into()),
    };
    if body.is_some() && !headers.contains_key(CONTENT_TYPE) {
        let is_json = serde_json::from_str::<serde::de::IgnoredAny>(body.as_deref().unwrap_or("")).is_ok();
        let content_type = if is_json { "application/json" } else { "text/plain; charset=utf-8" };
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    }

    let text_format = match args.get("format").map(Value::as_str) {
        None | Some(Some("raw")) => false,
        Some(Some("text")) => true,
        _ => return Err("\"format\" must be \"raw\" or \"text\"".into()),
    };
    if text_format && (extract.is_some() || jq.is_some()) {
        return Err("format=\"text\" cannot be combined with \"extract\" or \"jq\"".into());
    }
    let max_length = match args.get("max_length") {
        None => limits.default_output_chars,
        Some(v) => match v.as_u64() {
            Some(n) if n >= 1 && n <= limits.max_output_chars as u64 => n as usize,
            _ => return Err(format!("\"max_length\" must be an integer between 1 and {}", limits.max_output_chars)),
        },
    };
    let offset = match args.get("offset") {
        None => 0,
        Some(v) => v.as_u64().ok_or("\"offset\" must be a non-negative integer")? as usize,
    };
    let flag = |name: &str, default: bool| match args.get(name) {
        None => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("\"{name}\" must be a boolean")),
    };
    let include_headers = flag("include_headers", false)?;
    let follow_redirects = method == Method::Get && flag("follow_redirects", true)?;

    Ok(Args { url, headers, body, text_format, max_length, offset, include_headers, follow_redirects, extract, jq })
}

fn media_type(content_type: Option<&str>) -> String {
    content_type.unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase()
}

fn is_textual(content_type: Option<&str>, body: &[u8]) -> bool {
    let media = media_type(content_type);
    if media.is_empty() {
        return !body[..body.len().min(1024)].contains(&0);
    }
    media.starts_with("text/")
        || media.ends_with("/json")
        || media.ends_with("+json")
        || media.ends_with("/xml")
        || media.ends_with("+xml")
        || [
            "application/javascript",
            "application/ecmascript",
            "application/x-javascript",
            "application/x-www-form-urlencoded",
            "application/x-ndjson",
            "application/yaml",
            "application/x-yaml",
            "application/toml",
            "application/graphql",
            "application/sql",
        ]
        .contains(&media.as_str())
}

fn is_html(content_type: Option<&str>, text: &str) -> bool {
    let media = media_type(content_type);
    if !media.is_empty() {
        return media == "text/html" || media == "application/xhtml+xml";
    }
    let start = text.trim_start();
    // Bytes, not a str slice: byte 15 can fall inside a multi-byte character.
    let head = start.as_bytes()[..start.len().min(15)].to_ascii_lowercase();
    head.starts_with(b"<!doctype html") || head.starts_with(b"<html")
}

fn charset_label(content_type: Option<&str>, body: &[u8]) -> Option<String> {
    fn after_charset(text: &str) -> Option<String> {
        let lower = text.to_ascii_lowercase();
        let i = lower.find("charset")?;
        let rest = lower[i + 7..].trim_start().strip_prefix('=')?.trim_start();
        let label: String = rest
            .trim_start_matches(['"', '\''])
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
            .collect();
        (!label.is_empty()).then_some(label)
    }
    if let Some(label) = content_type.and_then(after_charset) {
        return Some(label);
    }
    if media_type(content_type) == "text/html" {
        let head = String::from_utf8_lossy(&body[..body.len().min(4096)]);
        let lower = head.to_ascii_lowercase();
        let meta = lower.find("<meta")?;
        return after_charset(&head[meta..]);
    }
    None
}

fn decode_text(body: &[u8], content_type: Option<&str>) -> String {
    let encoding = charset_label(content_type, body)
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    encoding.decode(body).0.into_owned()
}

fn header_text(value: &HeaderValue) -> String {
    String::from_utf8_lossy(value.as_bytes()).into_owned()
}

/// The result of `extract` / `jq`: the JSON text to show and notes about it.
struct Processed {
    text: String,
    notes: Vec<String>,
}

fn is_json_type(content_type: Option<&str>) -> bool {
    let media = media_type(content_type);
    media.ends_with("/json") || media.ends_with("+json")
}

/// Turns the response body into JSON: extracted from HTML, or the body itself.
/// CPU-bound, so it runs on the blocking pool.
fn parse_body(
    body: Vec<u8>,
    content_type: Option<String>,
    how: Option<Extract>,
) -> Result<(Value, Vec<String>), String> {
    let content_type = content_type.as_deref();
    let text = decode_text(&body, content_type);
    if let Some(how) = &how {
        let found = extract(&text, how)?;
        return Ok((found.value, found.notes));
    }
    match serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
        Ok(value) => Ok((value, Vec::new())),
        Err(e) if is_json_type(content_type) => Err(format!("the response body is not valid JSON: {e}")),
        Err(_) => {
            let media = media_type(content_type);
            let shown = if media.is_empty() { "unknown" } else { media.as_str() };
            let hint = if is_html(content_type, &text) {
                "; for an HTML page, add extract=\"next_data\", \"json_ld\" or \"script:<css selector>\""
            } else {
                ""
            };
            Err(format!("the response is not JSON (content-type {shown}), so jq cannot be applied{hint}"))
        }
    }
}

async fn process(response: &FetchResponse, args: &Args, ctx: &ToolContext<'_>) -> Result<Processed, String> {
    let limits = &ctx.config.limits;
    if response.truncated {
        return Err(format!(
            "the response is larger than the server's download limit of {} bytes (max_download_bytes), \
             so its JSON cannot be parsed",
            limits.max_download_bytes
        ));
    }
    if response.body.is_empty() {
        return Err("the response body is empty".into());
    }
    let content_type = response.headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let (body, extract) = (response.body.clone(), args.extract.clone());
    let (value, notes) = tokio::task::spawn_blocking(move || parse_body(body, content_type, extract))
        .await
        .map_err(|e| format!("internal error while parsing the response: {e}"))??;
    let text = match &args.jq {
        Some(filter) => {
            let input = serde_json::to_vec(&value).map_err(|e| format!("cannot serialize JSON: {e}"))?;
            drop(value);
            ctx.jq.run(filter, input).await?
        }
        None => tokio::task::spawn_blocking(move || serde_json::to_string_pretty(&value))
            .await
            .map_err(|e| format!("internal error while formatting JSON: {e}"))?
            .map_err(|e| format!("cannot serialize JSON: {e}"))?,
    };
    Ok(Processed { text, notes })
}

fn format_response(response: &FetchResponse, args: &Args, limits: &Limits, processed: Option<Processed>) -> String {
    let mut lines = vec![
        format!("HTTP {} {}", response.status.as_u16(), response.status.canonical_reason().unwrap_or(""))
            .trim_end()
            .to_owned(),
    ];
    if response.redirects > 0 {
        let plural = if response.redirects == 1 { "" } else { "s" };
        lines.push(format!("Final URL: {} (after {} redirect{plural})", response.url, response.redirects));
    }
    if args.include_headers {
        for (name, value) in &response.headers {
            lines.push(format!("{name}: {}", header_text(value)));
        }
    } else if processed.is_some() {
        // The body's headers (e.g. content-type: text/html) don't describe the JSON shown.
    } else {
        for name in SUMMARY_HEADERS {
            let values: Vec<String> = response.headers.get_all(name).iter().map(header_text).collect();
            if !values.is_empty() {
                lines.push(format!("{name}: {}", values.join(", ")));
            }
        }
    }

    let mut notes = Vec::new();
    let content_type = response.headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok());
    let mut text = String::new();
    if let Some(processed) = processed {
        text = processed.text;
        notes = processed.notes;
    } else if !response.body.is_empty() {
        if is_textual(content_type, &response.body) {
            text = decode_text(&response.body, content_type);
            if args.text_format && is_html(content_type, &text) {
                text = html_to_text(&text, &response.url);
            }
        } else {
            notes.push(format!("binary body of {} bytes not shown", response.body.len()));
        }
    }
    if response.truncated && !args.structured() {
        notes.push(format!(
            "download stopped at the server limit of {} bytes, so the body is incomplete",
            limits.max_download_bytes
        ));
    }

    let total = text.chars().count();
    let start = args.offset.min(total);
    let end = args.offset.saturating_add(args.max_length).min(total);
    let shown: String = text.chars().skip(start).take(end - start).collect();
    if args.offset > 0 || end < total {
        let more = if end < total { format!("; call again with offset={end} to read more") } else { String::new() };
        notes.push(format!("showing characters {start}-{end} of {total}{more}"));
    }
    if response.body.is_empty() && !args.structured() {
        notes.push("empty body".into());
    }

    lines.push(String::new());
    lines.push(shown);
    lines.extend(notes.into_iter().map(|n| format!("[{n}]")));
    lines.join("\n").trim_end().to_owned()
}

/// A fixed category for an extract/jq error message. The messages themselves stay
/// out of the log: jq errors quote the value they failed on and the worker's
/// stderr can carry `debug` output, both of which are fetched page data.
fn error_kind(message: &str) -> &'static str {
    const KINDS: [(&str, &str); 17] = [
        ("time limit", "jq_timeout"),
        ("memory limit", "jq_memory"),
        ("recursion too deep", "jq_recursion"),
        ("jq output exceeds", "jq_output_limit"),
        ("server is busy", "jq_busy"),
        ("jq syntax error", "jq_compile"),
        ("jq compile error", "jq_compile"),
        ("module loading not supported", "jq_compile"),
        ("jq error", "jq_runtime"),
        ("jq worker", "jq_worker"),
        ("download limit", "body_too_large"),
        ("not found", "extract_not_found"),
        ("is empty", "empty"),
        ("not JSON", "not_json"),
        ("valid JSON", "invalid_json"),
        ("CSS selector", "bad_selector"),
        ("cannot parse the HTML", "html_parse"),
    ];
    KINDS.iter().find(|(needle, _)| message.contains(needle)).map_or("other", |(_, kind)| kind)
}

fn tool_error(message: String) -> Value {
    json!({"content": [{"type": "text", "text": message}], "isError": true})
}

fn log_url(url: &Url) -> String {
    // Query strings often carry API keys, so they stay out of the log.
    format!("{}{}", url.origin().ascii_serialization(), url.path())
}

/// Runs a tool. Returns `None` if the tool doesn't exist for this client.
pub async fn call_tool(name: &str, args: &Value, ctx: &ToolContext<'_>) -> Option<Value> {
    if name == INFO_TOOL {
        let empty = args.as_object().is_none_or(|a| a.values().all(Value::is_null));
        return Some(if empty {
            json!({"content": [{"type": "text", "text": allowlist_info(ctx)}]})
        } else {
            tool_error("Invalid arguments: allowlist_info takes no arguments".to_owned())
        });
    }
    let method = method_for_tool(name).filter(|m| ctx.policy.allows(*m))?;
    let args = match validate(method, args, ctx.policy, ctx.config) {
        Ok(args) => args,
        Err(message) => return Some(tool_error(format!("Invalid arguments: {message}"))),
    };

    let started = Instant::now();
    let url = match parse_target_url(&args.url) {
        Ok(url) => url,
        Err(reason) => {
            // The raw URL may hold credentials ("user:pw@") or keys; log neither it nor the message quoting it.
            (ctx.log)(
                json!({"event": "denied", "client": ctx.client_name, "method": method.as_str(), "reason": "bad_url"}),
            );
            return Some(tool_error(format!("Denied: {reason}")));
        }
    };
    let request = FetchRequest {
        method,
        url: url.clone(),
        headers: args.headers.clone(),
        body: args.body.clone(),
        follow_redirects: args.follow_redirects,
    };
    let result = ctx.fetcher.fetch(ctx.policy, request).await;
    let ms = started.elapsed().as_millis() as u64;
    Some(match result {
        Ok(response) => {
            (ctx.log)(json!({
                "event": "request",
                "client": ctx.client_name,
                "method": method.as_str(),
                "url": log_url(&url),
                "final_url": (response.redirects > 0).then(|| log_url(&response.url)),
                "status": response.status.as_u16(),
                "bytes": response.body.len(),
                "ms": ms,
            }));
            let processed = if args.structured() {
                let started = Instant::now();
                let result = process(&response, &args, ctx).await;
                let ms = started.elapsed().as_millis() as u64;
                match result {
                    Ok(processed) => {
                        (ctx.log)(
                            json!({"event": "processed", "client": ctx.client_name, "url": log_url(&url), "chars": processed.text.len(), "ms": ms}),
                        );
                        Some(processed)
                    }
                    Err(error) => {
                        (ctx.log)(
                            json!({"event": "processing_failed", "client": ctx.client_name, "url": log_url(&url), "error_kind": error_kind(&error), "ms": ms}),
                        );
                        let status = response.status;
                        let reason = status.canonical_reason().unwrap_or("");
                        let context = if status.is_success() {
                            String::new()
                        } else {
                            format!(" (HTTP {} {reason})", status.as_u16())
                        };
                        return Some(tool_error(format!("Extraction failed{context}: {error}")));
                    }
                }
            } else {
                None
            };
            json!({"content": [{"type": "text", "text": format_response(&response, &args, &ctx.config.limits, processed)}]})
        }
        Err(FetchError::Denied(kind, reason)) => {
            // The message quotes full URLs, query strings included, so the log gets only its kind.
            (ctx.log)(
                json!({"event": "denied", "client": ctx.client_name, "method": method.as_str(), "url": log_url(&url), "reason": kind}),
            );
            tool_error(format!("Denied: {reason}"))
        }
        Err(FetchError::Failed(error)) => {
            (ctx.log)(
                json!({"event": "failed", "client": ctx.client_name, "method": method.as_str(), "url": log_url(&url), "error": error, "ms": ms}),
            );
            tool_error(format!("Request failed: {error}"))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{error_kind, is_html};

    #[test]
    fn sniffs_html_without_splitting_characters() {
        // Byte 15 falls inside the first "ä".
        assert!(!is_html(None, "Hello wörld, ääni"));
        assert!(is_html(None, "  <!DOCTYPE html><p>ä</p>"));
        assert!(is_html(None, "<HTML>"));
    }

    #[test]
    fn error_kinds_hide_the_message() {
        let secret = r#"{"agent": {"email": "someone@example.com"}}"#;
        assert_eq!(error_kind(&format!("jq error: cannot index {secret} with \"x\"")), "jq_runtime");
        assert_eq!(error_kind("jq syntax error: expected term at offset 2"), "jq_compile");
        assert_eq!(error_kind("cannot import \"x\": module loading not supported"), "jq_compile");
        assert_eq!(error_kind("jq filter stopped: exceeded the time limit of 2000 ms"), "jq_timeout");
        assert_eq!(error_kind("jq filter stopped: exceeded the memory limit of 256 MB"), "jq_memory");
        assert_eq!(error_kind(&format!("jq worker aborted: {secret}")), "jq_worker");
        assert_eq!(error_kind("not found: the page has no <script id=\"__NEXT_DATA__\">"), "extract_not_found");
        assert_eq!(
            error_kind("the response is not JSON (content-type text/html), so jq cannot be applied"),
            "not_json"
        );
        assert_eq!(error_kind("the response body is not valid JSON: EOF"), "invalid_json");
        assert_eq!(error_kind("something new"), "other");
    }
}
