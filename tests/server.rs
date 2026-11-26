//! End-to-end tests: a local target server, the MCP server in front of it, and
//! an HTTP client speaking MCP to the MCP server.

use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{any, get};
use serde_json::{Value, json};
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};
use web_search_mcp::config::{Config, hash_token, to_hex};
use web_search_mcp::{log, server};

const NEXT_DATA_HTML: &str = include_str!("fixtures/next_data.html");
const JSON_LD_HTML: &str = include_str!("fixtures/json_ld.html");
const PLAIN_HTML: &str = include_str!("fixtures/plain.html");

/// The filter of the issue's acceptance test, run against the saved Next.js page.
const GIGS_FILTER: &str = r#"[.. | objects | select(has("gigs") and has("gigCategories")) | .gigs[]
 | select(.roots == false)
 | {id, published_at, categories,
    title: (.description_en.title // .description_fi.title),
    location: (.description_en.location // .description_fi.location),
    agent: .agent.full_name}]"#;

const TOKEN: &str = "full-access-token";
const GET_ONLY_TOKEN: &str = "get-only-token";

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn echo(method: axum::http::Method, headers: axum::http::HeaderMap, body: String) -> Response {
    let headers: serde_json::Map<String, Value> =
        headers.iter().map(|(k, v)| (k.to_string(), json!(v.to_str().unwrap_or("")))).collect();
    (
        StatusCode::CREATED,
        [(header::CONTENT_TYPE, "application/json"), (header::HeaderName::from_static("x-extra"), "yes")],
        json!({"method": method.as_str(), "headers": headers, "body": body}).to_string(),
    )
        .into_response()
}

fn gzip(text: &str) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(text.as_bytes()).unwrap();
    encoder.finish().unwrap()
}

async fn start_target() -> String {
    let html = "<html><head><title>Test page</title></head><body><p>Hello <b>world</b></p></body></html>";
    serve(
        Router::new()
            .route("/page", get(move || async move { ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html) }))
            .route("/next", get(|| async { ([(header::CONTENT_TYPE, "text/html")], NEXT_DATA_HTML) }))
            .route("/jobs", get(|| async { ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], JSON_LD_HTML) }))
            .route("/plain", get(|| async { ([(header::CONTENT_TYPE, "text/html")], PLAIN_HTML) }))
            .route(
                "/missing",
                get(|| async { (StatusCode::NOT_FOUND, [(header::CONTENT_TYPE, "text/html")], PLAIN_HTML) }),
            )
            .route(
                "/api",
                get(|| async {
                    ([(header::CONTENT_TYPE, "application/json")], r#"{"items": [{"id": 1}, {"id": 2}]}"#)
                }),
            )
            .route("/echo", any(echo))
            .route("/redirect-ok", get(|| async { Redirect::to("/page") }))
            .route("/redirect-out", get(|| async { Redirect::to("https://evil.example/steal") }))
            .route("/redirect-loop", get(|| async { Redirect::to("/redirect-loop") }))
            .route(
                "/gzip",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/plain"), (header::CONTENT_ENCODING, "gzip")],
                        gzip("compressed hello"),
                    )
                }),
            )
            .route("/big", get(|| async { ([(header::CONTENT_TYPE, "text/plain")], "0123456789".repeat(1000)) }))
            .route(
                "/binary",
                get(|| async { ([(header::CONTENT_TYPE, "application/octet-stream")], vec![0u8, 1, 2, 3, 255]) }),
            )
            .route(
                "/latin1",
                get(|| async {
                    ([(header::CONTENT_TYPE, "text/plain; charset=iso-8859-1")], vec![0x50, 0xe4, 0xe4, 0x20, 0xf6])
                }),
            )
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    "late"
                }),
            ),
    )
    .await
}

fn config_toml(target: &str, extra: &str) -> String {
    format!(
        r#"
allow_private_networks = true
{extra}
[limits]
timeout_ms = 1000
max_download_bytes = 5000
jq_timeout_ms = 1500
max_concurrent_jq = 8

[[clients]]
name = "full"
token_sha256 = "{full}"
[clients.allow]
GET = ["{target}/*"]
POST = ["{target}/echo"]
PUT = ["{target}/echo"]

[[clients]]
name = "get-only"
token_sha256 = "{get_only}"
[clients.allow]
GET = ["*"]

[presets.gigs]
description = "Open gigs from the test site"
url = "{target}/next"
extract = "next_data"
jq = '''{gigs_filter}'''

[presets.jobs]
url = "{target}/jobs"
extract = "json_ld"
"#,
        gigs_filter = GIGS_FILTER,
        full = to_hex(&hash_token(TOKEN)),
        get_only = to_hex(&hash_token(GET_ONLY_TOKEN)),
    )
}

async fn start_mcp(target: &str, extra: &str) -> String {
    let config = Config::from_toml(&config_toml(target, extra)).unwrap();
    let worker = std::path::PathBuf::from(env!("CARGO_BIN_EXE_web-search-mcp"));
    format!("{}/mcp", serve(server::router_with_jq_worker(config, log::null_logger(), worker).unwrap()).await)
}

struct Env {
    target: String,
    mcp: String,
}

/// One target and one default MCP server shared by all tests, on a runtime that outlives each test.
fn env() -> &'static Env {
    static ENV: OnceLock<Env> = OnceLock::new();
    ENV.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                let target = start_target().await;
                let mcp = start_mcp(&target, "").await;
                tx.send(Env { target, mcp }).unwrap();
                std::future::pending::<()>().await;
            });
        });
        rx.recv().unwrap()
    })
}

struct Reply {
    status: StatusCode,
    headers: reqwest::header::HeaderMap,
    body: Value,
}

async fn post(url: &str, body: String, token: Option<&str>, headers: &[(&str, &str)]) -> Reply {
    let mut request = reqwest::Client::new()
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(body);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let text = response.text().await.unwrap();
    let body = if text.is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(Value::String(text)) };
    Reply { status, headers, body }
}

async fn rpc(url: &str, method: &str, params: Value) -> Reply {
    rpc_with(url, method, params, Some(TOKEN), &[]).await
}

async fn rpc_with(url: &str, method: &str, params: Value, token: Option<&str>, headers: &[(&str, &str)]) -> Reply {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    post(url, body, token, headers).await
}

async fn call(url: &str, name: &str, args: Value, token: &str, headers: &[(&str, &str)]) -> Value {
    rpc_with(url, "tools/call", json!({"name": name, "arguments": args}), Some(token), headers).await.body
}

async fn call_text(url: &str, name: &str, args: Value) -> String {
    let body = call(url, name, args, TOKEN, &[]).await;
    body["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("no text in {body}")).to_owned()
}

async fn tool_names(url: &str, token: &str, headers: &[(&str, &str)]) -> Vec<String> {
    let reply = rpc_with(url, "tools/list", json!({}), Some(token), headers).await;
    reply.body["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_owned()).collect()
}

#[tokio::test]
async fn rejects_missing_and_wrong_tokens() {
    let env = env();
    for token in [None, Some("wrong")] {
        let reply = rpc_with(&env.mcp, "tools/list", json!({}), token, &[]).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert_eq!(reply.headers["www-authenticate"], "Bearer");
    }
}

#[tokio::test]
async fn initialize_negotiates_the_protocol_version() {
    let env = env();
    let known = rpc(&env.mcp, "initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}})).await;
    assert_eq!(known.body["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(known.body["result"]["capabilities"], json!({"tools": {"listChanged": false}}));
    let unknown = rpc(&env.mcp, "initialize", json!({"protocolVersion": "1999-01-01"})).await;
    assert_eq!(unknown.body["result"]["protocolVersion"], "2025-11-25");
}

#[tokio::test]
async fn lists_one_tool_per_allowed_method() {
    let env = env();
    assert_eq!(tool_names(&env.mcp, TOKEN, &[]).await, ["http_get", "http_post", "http_put", "allowlist_info"]);
    assert_eq!(tool_names(&env.mcp, GET_ONLY_TOKEN, &[]).await, ["http_get", "allowlist_info"]);
    let reply = rpc(&env.mcp, "tools/list", json!({})).await;
    let tools = &reply.body["result"]["tools"];
    assert!(tools[0]["description"].as_str().unwrap().contains(&format!("- {}/*", env.target)));
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    assert!(tools[0]["inputSchema"]["properties"].get("body").is_none());
    assert!(tools[1]["inputSchema"]["properties"].get("body").is_some());
}

#[tokio::test]
async fn client_headers_narrow_tools_and_urls() {
    let env = env();
    let only_page = format!("{}/page", env.target);
    let headers = [("x-allow-get", only_page.as_str())];
    assert_eq!(tool_names(&env.mcp, TOKEN, &headers).await, ["http_get", "allowlist_info"]);
    let ok = call(&env.mcp, "http_get", json!({"url": only_page}), TOKEN, &headers).await;
    assert!(ok["result"]["isError"].is_null(), "{ok}");
    let denied = call(&env.mcp, "http_get", json!({"url": format!("{}/big", env.target)}), TOKEN, &headers).await;
    assert_eq!(denied["result"]["isError"], true);
    assert!(denied["result"]["content"][0]["text"].as_str().unwrap().starts_with("Denied: GET "));
    let post = call(&env.mcp, "http_post", json!({"url": format!("{}/echo", env.target)}), TOKEN, &headers).await;
    assert_eq!(post["error"]["code"], -32602, "POST isn't exposed when the client lists only GET");
}

#[tokio::test]
async fn token_and_allowlist_in_the_url() {
    let env = env();
    let target = &env.target;
    let query = format!(
        "?allow_get={}",
        url::form_urlencoded::byte_serialize(format!("{target}/gzip").as_bytes()).collect::<String>()
    );

    // Disabled by default.
    let disabled = rpc_with(&format!("{}/{TOKEN}{query}", env.mcp), "tools/list", json!({}), None, &[]).await;
    assert_eq!(disabled.status, StatusCode::NOT_FOUND);

    let mcp = start_mcp(target, "allow_token_in_url = true").await;
    let url = format!("{mcp}/{TOKEN}{query}");
    let reply = rpc_with(&url, "tools/list", json!({}), None, &[]).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body["result"]["tools"].as_array().unwrap().len(), 2);
    let ok = rpc_with(
        &url,
        "tools/call",
        json!({"name": "http_get", "arguments": {"url": format!("{target}/gzip")}}),
        None,
        &[],
    )
    .await;
    assert!(ok.body["result"]["isError"].is_null());
    let denied = rpc_with(
        &url,
        "tools/call",
        json!({"name": "http_get", "arguments": {"url": format!("{target}/page")}}),
        None,
        &[],
    )
    .await;
    assert_eq!(denied.body["result"]["isError"], true);
    let wrong = rpc_with(&format!("{mcp}/wrong-token"), "tools/list", json!({}), None, &[]).await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn header_token_with_allowlist_in_the_url() {
    // The setup a Claude connector uses: token in a request header, allowlist in the URL.
    let env = env();
    let target = &env.target;
    let encoded: String = url::form_urlencoded::byte_serialize(format!("{target}/gzip").as_bytes()).collect();
    let url = format!("{}?allow_get={encoded}", env.mcp);
    assert_eq!(tool_names(&url, TOKEN, &[]).await, ["http_get", "allowlist_info"]);
    let ok = call(&url, "http_get", json!({"url": format!("{target}/gzip")}), TOKEN, &[]).await;
    assert!(ok["result"]["isError"].is_null(), "{ok}");
    let denied = call(&url, "http_get", json!({"url": format!("{target}/page")}), TOKEN, &[]).await;
    assert_eq!(denied["result"]["isError"], true);
}

#[tokio::test]
async fn allowlist_info_reports_both_lists_and_their_sources() {
    let env = env();
    let target = &env.target;
    let server_only = call_text(&env.mcp, "allowlist_info", json!({})).await;
    let expected_get =
        format!("GET (http_get): enabled\n  Server allowlist:\n    - {target}/*\n  Connector allowlist: not set\n");
    assert!(server_only.starts_with("Allowlists for client \"full\".\n"), "{server_only}");
    assert!(server_only.contains("under [clients.allow] in the [[clients]] entry named \"full\""));
    assert!(server_only.contains(&expected_get), "{server_only}");
    assert!(
        server_only.contains("PATCH (http_patch): disabled (no patterns in config.toml)\n  Server allowlist: none")
    );
    assert!(server_only.contains("requests to private networks are allowed; timeout 1000 ms"));
    assert!(server_only.ends_with("This connection sent its token in the Authorization header."));

    let page = format!("{target}/page");
    let narrowed = call(&env.mcp, "allowlist_info", json!({}), TOKEN, &[("x-allow-get", page.as_str())]).await;
    let text = narrowed["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains(&format!("  Connector allowlist:\n    - {page}\n")), "{text}");
    assert!(text.contains("POST (http_post): disabled (the connector allowlist has no allow_post patterns)"));

    let with_args = call_text(&env.mcp, "allowlist_info", json!({"verbose": true})).await;
    assert_eq!(with_args, "Invalid arguments: allowlist_info takes no arguments");
}

#[tokio::test]
async fn invalid_client_allowlist_is_a_400() {
    let env = env();
    let reply = rpc_with(&env.mcp, "tools/list", json!({}), Some(TOKEN), &[("x-allow-get", "not-a-url")]).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(reply.body["error"]["message"].as_str().unwrap().contains("Invalid client allowlist"));
}

#[tokio::test]
async fn get_returns_status_headers_and_body() {
    let env = env();
    let url = format!("{}/page", env.target);
    assert_eq!(
        call_text(&env.mcp, "http_get", json!({"url": url})).await,
        "HTTP 200 OK\ncontent-type: text/html; charset=utf-8\n\n\
         <html><head><title>Test page</title></head><body><p>Hello <b>world</b></p></body></html>"
    );
    assert_eq!(
        call_text(&env.mcp, "http_get", json!({"url": url, "format": "text"})).await,
        "HTTP 200 OK\ncontent-type: text/html; charset=utf-8\n\nTitle: Test page\n\nHello world"
    );
}

#[tokio::test]
async fn post_sends_the_body_with_a_default_content_type() {
    let env = env();
    let url = format!("{}/echo", env.target);
    let text = call_text(
        &env.mcp,
        "http_post",
        json!({"url": url, "body": "{\"a\":1}", "headers": {"X-Custom": "v"}, "include_headers": true}),
    )
    .await;
    assert!(text.starts_with("HTTP 201 Created\n"), "{text}");
    assert!(text.contains("\nx-extra: yes\n"));
    let echoed: Value = serde_json::from_str(text.split_once("\n\n").unwrap().1).unwrap();
    assert_eq!(echoed["method"], "POST");
    assert_eq!(echoed["body"], "{\"a\":1}");
    assert_eq!(echoed["headers"]["content-type"], "application/json");
    assert_eq!(echoed["headers"]["x-custom"], "v");
    assert!(echoed["headers"]["user-agent"].as_str().unwrap().starts_with("web-search-mcp/"));

    let plain = call_text(&env.mcp, "http_put", json!({"url": url, "body": "hi"})).await;
    let echoed: Value = serde_json::from_str(plain.split_once("\n\n").unwrap().1).unwrap();
    assert_eq!(echoed["method"], "PUT");
    assert_eq!(echoed["headers"]["content-type"], "text/plain; charset=utf-8");
}

#[tokio::test]
async fn each_method_has_its_own_allowlist() {
    let env = env();
    let denied =
        call(&env.mcp, "http_post", json!({"url": format!("{}/page", env.target), "body": "x"}), TOKEN, &[]).await;
    assert_eq!(denied["result"]["isError"], true);
    assert!(denied["result"]["content"][0]["text"].as_str().unwrap().starts_with("Denied: POST "));
    let patch = call(&env.mcp, "http_patch", json!({"url": format!("{}/echo", env.target)}), TOKEN, &[]).await;
    assert_eq!(patch["error"]["code"], -32602);
}

#[tokio::test]
async fn redirects_are_followed_only_to_allowed_urls() {
    let env = env();
    let t = &env.target;
    let ok = call_text(&env.mcp, "http_get", json!({"url": format!("{t}/redirect-ok")})).await;
    assert!(ok.starts_with(&format!("HTTP 200 OK\nFinal URL: {t}/page (after 1 redirect)")), "{ok}");
    let out = call_text(&env.mcp, "http_get", json!({"url": format!("{t}/redirect-out")})).await;
    assert!(
        out.starts_with(&format!(
            "Denied: redirect from {t}/redirect-out was blocked: GET https://evil.example/steal is not allowed"
        )),
        "{out}"
    );
    let manual =
        call_text(&env.mcp, "http_get", json!({"url": format!("{t}/redirect-out"), "follow_redirects": false})).await;
    assert!(manual.starts_with("HTTP 303 See Other\nlocation: https://evil.example/steal"), "{manual}");
    let looping = call_text(&env.mcp, "http_get", json!({"url": format!("{t}/redirect-loop")})).await;
    assert_eq!(looping, "Request failed: too many redirects (limit 5)");
}

#[tokio::test]
async fn decompression_charsets_and_binary_bodies() {
    let env = env();
    let t = &env.target;
    assert!(
        call_text(&env.mcp, "http_get", json!({"url": format!("{t}/gzip")})).await.ends_with("\n\ncompressed hello")
    );
    assert!(call_text(&env.mcp, "http_get", json!({"url": format!("{t}/latin1")})).await.ends_with("\n\nPää ö"));
    assert!(
        call_text(&env.mcp, "http_get", json!({"url": format!("{t}/binary")}))
            .await
            .ends_with("[binary body of 5 bytes not shown]")
    );
}

#[tokio::test]
async fn long_bodies_are_paged_and_capped() {
    let env = env();
    let url = format!("{}/big", env.target);
    let first = call_text(&env.mcp, "http_get", json!({"url": url, "max_length": 15})).await;
    assert!(first.contains("\n\n012345678901234\n"), "{first}");
    assert!(first.contains("[download stopped at the server limit of 5000 bytes"));
    assert!(first.ends_with("[showing characters 0-15 of 5000; call again with offset=15 to read more]"));
    let next = call_text(&env.mcp, "http_get", json!({"url": url, "max_length": 15, "offset": 15})).await;
    assert!(next.contains("\n\n567890123456789\n"), "{next}");
}

#[tokio::test]
async fn argument_errors_are_tool_errors() {
    let env = env();
    let url = format!("{}/page", env.target);
    for args in [
        json!({}),
        json!({"url": url, "headers": {"Host": "evil"}}),
        json!({"url": url, "headers": {"X-A": "a\r\nInjected: 1"}}),
        json!({"url": url, "body": "x"}),
        json!({"url": url, "max_length": 0}),
        json!({"url": url, "format": "markdown"}),
        json!({"url": url, "constructor": 1}),
    ] {
        let text = call_text(&env.mcp, "http_get", args.clone()).await;
        assert!(text.starts_with("Invalid arguments: "), "{args}: {text}");
    }
    let text = call_text(&env.mcp, "http_get", json!({"url": "file:///etc/passwd"})).await;
    assert!(text.starts_with("Denied: only http and https"), "{text}");
}

#[tokio::test]
async fn timeouts() {
    let env = env();
    let text = call_text(&env.mcp, "http_get", json!({"url": format!("{}/slow", env.target)})).await;
    assert_eq!(text, "Request failed: timed out after 1000 ms");
}

#[tokio::test]
async fn private_networks_are_blocked_unless_enabled() {
    let env = env();
    let config =
        config_toml(&env.target, "").replace("allow_private_networks = true", "allow_private_networks = false");
    let mcp = format!(
        "{}/mcp",
        serve(server::router(Config::from_toml(&config).unwrap(), log::null_logger()).unwrap()).await
    );

    let literal = call_text(&mcp, "http_get", json!({"url": format!("{}/page", env.target)})).await;
    assert!(literal.starts_with("Denied: 127.0.0.1 is a non-public address"), "{literal}");
    let port = url::Url::parse(&env.target).unwrap().port().unwrap();
    let via_dns =
        call(&mcp, "http_get", json!({"url": format!("http://localhost:{port}/page")}), GET_ONLY_TOKEN, &[]).await;
    let text = via_dns["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("Denied: localhost resolves only to non-public addresses"), "{text}");
}

#[tokio::test]
async fn transport_details() {
    let env = env();
    let notification =
        post(&env.mcp, json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(), Some(TOKEN), &[])
            .await;
    assert_eq!(notification.status, StatusCode::ACCEPTED);
    assert!(notification.body.is_null());

    let get = reqwest::Client::new().get(&env.mcp).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(get.status(), StatusCode::METHOD_NOT_ALLOWED);

    let origin = rpc_with(&env.mcp, "ping", json!({}), Some(TOKEN), &[("origin", "https://evil.example")]).await;
    assert_eq!(origin.status, StatusCode::FORBIDDEN);
    let bad_version =
        rpc_with(&env.mcp, "ping", json!({}), Some(TOKEN), &[("mcp-protocol-version", "1999-01-01")]).await;
    assert_eq!(bad_version.status, StatusCode::BAD_REQUEST);
    let good_version =
        rpc_with(&env.mcp, "ping", json!({}), Some(TOKEN), &[("mcp-protocol-version", "2025-06-18")]).await;
    assert_eq!(good_version.status, StatusCode::OK);

    let parse = post(&env.mcp, "{not json".into(), Some(TOKEN), &[]).await;
    assert_eq!(parse.status, StatusCode::BAD_REQUEST);
    assert_eq!(parse.body["error"]["code"], -32700);

    assert_eq!(rpc(&env.mcp, "resources/list", json!({})).await.body["error"]["code"], -32601);

    let batch = json!([
        {"jsonrpc": "2.0", "id": "a", "method": "ping"},
        {"jsonrpc": "2.0", "method": "notifications/initialized"}
    ]);
    let reply = post(&env.mcp, batch.to_string(), Some(TOKEN), &[]).await;
    assert_eq!(reply.body, json!([{"jsonrpc": "2.0", "id": "a", "result": {}}]));

    let base = env.mcp.trim_end_matches("/mcp");
    assert_eq!(reqwest::get(format!("{base}/healthz")).await.unwrap().status(), StatusCode::OK);
    assert_eq!(reqwest::get(format!("{base}/other")).await.unwrap().status(), StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------
// extract / jq / preset
// ---------------------------------------------------------------------------

async fn call_result(url: &str, args: Value) -> (String, bool) {
    let body = call(url, "http_get", args, TOKEN, &[]).await;
    let result = &body["result"];
    let text = result["content"][0]["text"].as_str().unwrap_or_else(|| panic!("no text in {body}")).to_owned();
    (text, result["isError"] == true)
}

/// The JSON after the status line.
fn json_body(text: &str) -> Value {
    let (head, json) = text.split_once("\n\n").unwrap_or_else(|| panic!("no body in {text:?}"));
    assert!(head.starts_with("HTTP 200"), "{text}");
    serde_json::from_str(json).unwrap_or_else(|e| panic!("{e}: {json}"))
}

#[tokio::test]
async fn extract_next_data_and_filter_with_jq() {
    let env = env();
    let jq = r#"[.. | objects | select(has("gigs") and has("gigCategories")) | .gigs[] | select(.roots == false) | .id] | length"#;
    let (text, error) =
        call_result(&env.mcp, json!({"url": format!("{}/next", env.target), "extract": "next_data", "jq": jq})).await;
    assert!(!error, "{text}");
    assert_eq!(text, "HTTP 200 OK\n\n3");

    // Without jq: the whole embedded JSON, pretty-printed, keys in document order.
    let (text, error) =
        call_result(&env.mcp, json!({"url": format!("{}/next", env.target), "extract": "next_data"})).await;
    assert!(!error, "{text}");
    assert!(text.starts_with("HTTP 200 OK\n\n{\n  \"props\": {"), "{text}");
    assert_eq!(json_body(&text)["page"], "/gigs");
}

#[tokio::test]
async fn presets_supply_url_extract_and_jq() {
    let env = env();
    let (text, error) = call_result(&env.mcp, json!({"preset": "gigs"})).await;
    assert!(!error, "{text}");
    assert!(text.len() < 40_000);
    let gigs = json_body(&text);
    let gigs = gigs.as_array().unwrap();
    assert_eq!(gigs.len(), 3);
    for gig in gigs {
        assert!(gig["title"].is_string() && gig["published_at"].is_string(), "{gig}");
    }
    assert_eq!(gigs[0]["title"], "Cloud & Platform Engineer");
    assert_eq!(gigs[1]["title"], "Ohjelmistotestaaja");

    // Explicit arguments override the preset's.
    let (text, _) = call_result(
        &env.mcp,
        json!({"preset": "gigs", "jq": "[.. | objects | select(has(\"gigCategories\")) | .gigs[]] | length"}),
    )
    .await;
    assert_eq!(json_body(&text), json!(4));
    let (text, error) = call_result(&env.mcp, json!({"preset": "gigs", "url": format!("{}/plain", env.target)})).await;
    assert!(error && text.contains("not found"), "{text}");

    let (text, error) =
        call_result(&env.mcp, json!({"preset": "jobs", "jq": "map(.title // .[\"@graph\"][0].title)"})).await;
    assert!(!error, "{text}");
    let (json, note) = text.rsplit_once('\n').unwrap();
    assert_eq!(json_body(json), json!([null, "Backend Developer", "Data Engineer"]));
    assert_eq!(note, "[skipped 1 of 4 JSON-LD blocks that are not valid JSON (trailing comma at line 1 column 77)]");

    let (text, error) = call_result(&env.mcp, json!({"preset": "nope"})).await;
    assert!(error);
    assert_eq!(text, "Invalid arguments: unknown preset \"nope\"; available: gigs, jobs");
}

#[tokio::test]
async fn presets_are_listed_and_still_subject_to_the_allowlist() {
    let env = env();
    let reply = rpc(&env.mcp, "tools/list", json!({})).await;
    let get = &reply.body["result"]["tools"][0];
    assert_eq!(get["name"], "http_get");
    assert_eq!(get["inputSchema"]["properties"]["preset"]["enum"], json!(["gigs", "jobs"]));
    assert_eq!(get["inputSchema"]["required"], json!([]));
    let description = get["description"].as_str().unwrap();
    assert!(description.contains("- gigs: Open gigs from the test site"), "{description}");
    assert!(description.contains(&format!("- jobs: {}/jobs", env.target)), "{description}");

    // A connector allowlist that excludes the preset's URL hides and blocks it.
    let only_api = format!("{}/api", env.target);
    let headers = [("x-allow-get", only_api.as_str())];
    let reply = rpc_with(&env.mcp, "tools/list", json!({}), Some(TOKEN), &headers).await;
    let schema = &reply.body["result"]["tools"][0]["inputSchema"];
    assert!(schema["properties"]["preset"].get("enum").is_none(), "{schema}");
    assert_eq!(schema["required"], json!(["url"]));
    let body = call(&env.mcp, "http_get", json!({"preset": "gigs"}), TOKEN, &headers).await;
    assert_eq!(body["result"]["isError"], true);
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(text, "Invalid arguments: unknown preset \"gigs\"; no presets are available");
    let body = call(&env.mcp, "http_get", json!({"preset": "jobs", "url": only_api}), TOKEN, &headers).await;
    assert_eq!(body["result"]["isError"], true, "{body}");
}

#[tokio::test]
async fn extraction_errors_are_clear() {
    let env = env();
    let target = &env.target;
    let (text, error) = call_result(&env.mcp, json!({"url": format!("{target}/plain"), "extract": "next_data"})).await;
    assert!(error);
    assert!(text.starts_with("Extraction failed: not found: the page has no <script id=\"__NEXT_DATA__\">"), "{text}");
    let (text, _) = call_result(&env.mcp, json!({"url": format!("{target}/missing"), "extract": "json_ld"})).await;
    assert!(text.starts_with("Extraction failed (HTTP 404 Not Found): not found"), "{text}");
    let (text, _) = call_result(&env.mcp, json!({"url": format!("{target}/plain"), "jq": "."})).await;
    assert!(text.contains("not JSON (content-type text/html)") && text.contains("add extract="), "{text}");
    let (text, _) = call_result(&env.mcp, json!({"url": format!("{target}/big"), "jq": "."})).await;
    assert!(text.contains("larger than the server's download limit of 5000 bytes"), "{text}");
    let (text, _) =
        call_result(&env.mcp, json!({"url": format!("{target}/next"), "extract": "next_data", "jq": ".["})).await;
    assert!(text.starts_with("Extraction failed: jq syntax error"), "{text}");
    let (text, _) =
        call_result(&env.mcp, json!({"url": format!("{target}/next"), "extract": "next_data", "jq": ".page | .x"}))
            .await;
    assert!(text.starts_with("Extraction failed: jq error: cannot index"), "{text}");
    let (text, _) = call_result(&env.mcp, json!({"url": format!("{target}/api"), "jq": "[range(10000)]"})).await;
    assert!(text.contains("jq output exceeds the server limit of 5000 bytes"), "{text}");

    for (args, message) in [
        (json!({"url": format!("{target}/next"), "extract": "html"}), "\"extract\" must be"),
        (json!({"url": format!("{target}/next"), "extract": "next_data", "format": "text"}), "cannot be combined"),
        (json!({"url": format!("{target}/next"), "jq": ""}), "\"jq\" must be a non-empty string"),
        (json!({"extract": "next_data"}), "\"url\" must be a non-empty string"),
    ] {
        let (text, error) = call_result(&env.mcp, args).await;
        assert!(error && text.starts_with("Invalid arguments") && text.contains(message), "{text}");
    }
}

#[tokio::test]
async fn jq_on_json_responses_and_paging() {
    let env = env();
    let url = format!("{}/api", env.target);
    let (text, error) = call_result(&env.mcp, json!({"url": url, "jq": ".items[] | .id"})).await;
    assert!(!error, "{text}");
    assert_eq!(text, "HTTP 200 OK\n\n1\n2");
    let (text, _) = call_result(&env.mcp, json!({"url": url, "jq": ".items", "max_length": 10, "offset": 2})).await;
    assert!(text.starts_with("HTTP 200 OK\n\n  {\n    \"i\n[showing"), "{text}");
    assert!(text.ends_with("[showing characters 2-12 of 44; call again with offset=12 to read more]"), "{text}");
}

#[tokio::test]
async fn jq_cannot_read_the_environment() {
    // SAFETY: set before any worker starts in this test; other tests don't read it.
    unsafe { std::env::set_var("WEB_SEARCH_MCP_TEST_SECRET", "hunter2") };
    let env = env();
    let url = format!("{}/api", env.target);
    for filter in ["$ENV", "env", "[$ENV, env] | map(keys)"] {
        let (text, error) = call_result(&env.mcp, json!({"url": url, "jq": filter})).await;
        assert!(!error, "{text}");
        assert!(!text.contains("hunter2") && !text.contains("PATH"), "{text}");
    }
    let (text, _) = call_result(&env.mcp, json!({"url": url, "jq": "$ENV"})).await;
    assert_eq!(text, "HTTP 200 OK\n\n{}");
    let (text, error) = call_result(&env.mcp, json!({"url": url, "jq": "import \"/etc/passwd\" as $p; $p"})).await;
    assert!(error && text.contains("module loading not supported"), "{text}");
}

#[tokio::test]
async fn runaway_jq_filters_are_stopped_without_blocking_the_server() {
    let env = env();
    let url = format!("{}/api", env.target);
    let started = std::time::Instant::now();
    let runaway = tokio::spawn({
        let mcp = env.mcp.clone();
        let url = url.clone();
        async move { call_result(&mcp, json!({"url": url, "jq": "[range(1e12)]"})).await }
    });
    // Other requests are answered while the filter runs.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let quick = std::time::Instant::now();
    let (text, error) = call_result(&env.mcp, json!({"url": url, "jq": ".items | length"})).await;
    assert!(!error && text.ends_with("\n2"), "{text}");
    assert!(quick.elapsed() < std::time::Duration::from_millis(1000), "{:?}", quick.elapsed());

    let (text, error) = runaway.await.unwrap();
    assert!(error, "{text}");
    assert!(text.contains("exceeded the time limit of 1500 ms"), "{text}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));

    // Deep recursion and huge allocations end in an error, not a crash.
    let (text, _) = call_result(&env.mcp, json!({"url": url, "jq": "def f: f + 1; f"})).await;
    assert!(text.contains("recursion too deep"), "{text}");
    let (text, _) = call_result(&env.mcp, json!({"url": url, "jq": "[range(1e8)] | length"})).await;
    assert!(text.contains("memory limit") || text.contains("time limit"), "{text}");
    let (text, _) = call_result(&env.mcp, json!({"url": url, "jq": ".items | length"})).await;
    assert!(text.ends_with("\n2"), "{text}");
}

// ---------------------------------------------------------------------------
// secrets: log contents and redirects
// ---------------------------------------------------------------------------

#[tokio::test]
async fn secrets_in_urls_stay_out_of_the_log() {
    let env = env();
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let logger: log::Logger = Arc::new({
        let lines = lines.clone();
        move |entry: Value| lines.lock().unwrap().push(entry.to_string())
    });
    let config = Config::from_toml(&config_toml(&env.target, "")).unwrap();
    let worker = std::path::PathBuf::from(env!("CARGO_BIN_EXE_web-search-mcp"));
    let mcp = format!("{}/mcp", serve(server::router_with_jq_worker(config, logger, worker).unwrap()).await);

    // Not allowlisted, embedded credentials, and a network failure (nothing listens on port 1).
    for (url, token) in [
        ("https://other.example/x?api_key=SECRET", TOKEN),
        ("https://user:SECRET@other.example/x", TOKEN),
        ("http://127.0.0.1:1/x?api_key=SECRET", GET_ONLY_TOKEN),
    ] {
        let body = call(&mcp, "http_get", json!({"url": url}), token, &[]).await;
        assert_eq!(body["result"]["isError"], true, "{body}");
    }
    let lines = lines.lock().unwrap();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines.iter().all(|l| !l.contains("SECRET")), "{lines:?}");
    assert!(lines[0].contains(r#""reason":"not_allowlisted""#), "{lines:?}");
    assert!(lines[1].contains(r#""reason":"bad_url""#), "{lines:?}");
    assert!(lines[2].contains(r#""event":"failed""#), "{lines:?}");
}

#[tokio::test]
async fn redirects_to_another_origin_drop_credentials() {
    let env = env();
    let elsewhere = format!("{}/echo", env.target);
    // A second server: its redirect to the target crosses origins (another port).
    let site = serve(
        Router::new()
            .route("/echo", any(echo))
            .route("/same", get(|| async { Redirect::to("/echo") }))
            .route("/cross", get(move || std::future::ready(Redirect::to(&elsewhere)))),
    )
    .await;
    let headers = json!({"Authorization": "Bearer t", "Cookie": "s=1", "X-Other": "kept"});
    for (path, credentials_kept) in [("/same", true), ("/cross", false)] {
        let args = json!({"url": format!("{site}{path}"), "headers": headers});
        let body = call(&env.mcp, "http_get", args, GET_ONLY_TOKEN, &[]).await;
        let text = body["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("no text in {body}"));
        let (_, json) = text.split_once("\n\n").unwrap_or_else(|| panic!("no body in {text:?}"));
        let echoed = &serde_json::from_str::<Value>(json).unwrap()["headers"];
        assert_eq!(echoed["authorization"].is_string(), credentials_kept, "{path}: {text}");
        assert_eq!(echoed["cookie"].is_string(), credentials_kept, "{path}: {text}");
        assert_eq!(echoed["x-other"], "kept", "{path}: {text}");
    }
}

// ---------------------------------------------------------------------------
// OAuth sign-in through an upstream OIDC provider
// ---------------------------------------------------------------------------

const CLAUDE_CALLBACK: &str = "https://claude.ai/api/mcp/auth_callback";

/// A fake provider: the code becomes the access token, and the access token names the user.
async fn start_idp() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let doc = json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "userinfo_endpoint": format!("{base}/userinfo"),
    });
    let app = Router::new()
        .route("/.well-known/openid-configuration", get(move || async move { json_reply(doc) }))
        .route(
            "/token",
            axum::routing::post(|body: String| async move {
                let form: std::collections::HashMap<String, String> =
                    url::form_urlencoded::parse(body.as_bytes()).into_owned().collect();
                assert_eq!(form["client_secret"], "idp-secret");
                json_reply(json!({"access_token": form["code"], "token_type": "Bearer"}))
            }),
        )
        .route(
            "/userinfo",
            get(|headers: axum::http::HeaderMap| async move {
                let user = headers["authorization"].to_str().unwrap().trim_start_matches("Bearer ").to_owned();
                json_reply(json!({"email": format!("{user}@Example.com"), "email_verified": user != "mallory"}))
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn json_reply(value: Value) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], value.to_string()).into_response()
}

async fn get_json(url: String) -> Value {
    serde_json::from_str(&reqwest::get(url).await.unwrap().text().await.unwrap()).unwrap()
}

fn with_query(url: String, pairs: &[(&str, &str)]) -> String {
    let mut url = url::Url::parse(&url).unwrap();
    url.query_pairs_mut().extend_pairs(pairs);
    url.into()
}

fn query_param(location: &str, key: &str) -> String {
    let url = url::Url::parse(location).unwrap();
    url.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned()).unwrap_or_default()
}

#[tokio::test]
async fn oauth_sign_in_maps_allowed_users_to_clients() {
    let env = env();
    let idp = start_idp().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let oauth = format!(
        "[oauth]\npublic_url = \"{base}\"\nissuer = \"{idp}\"\nclient_id = \"idp-client\"\n\
         client_secret = \"idp-secret\"\nsigning_secret = \"0123456789abcdef0123456789abcdef\"\n"
    );
    let toml = config_toml(&env.target, &oauth)
        .replace("name = \"full\"\n", "name = \"full\"\nusers = [\"alice@example.com\"]\n");
    let worker = std::path::PathBuf::from(env!("CARGO_BIN_EXE_web-search-mcp"));
    let app = server::router_with_jq_worker(Config::from_toml(&toml).unwrap(), log::null_logger(), worker).unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mcp = format!("{base}/mcp");
    let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();

    // Discovery: 401 -> protected resource metadata -> authorization server metadata.
    let unauthorized = rpc_with(&mcp, "tools/list", json!({}), None, &[]).await;
    assert_eq!(
        unauthorized.headers["www-authenticate"],
        format!("Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource\"").as_str()
    );
    let prm = get_json(format!("{base}/.well-known/oauth-protected-resource")).await;
    assert_eq!(prm["resource"], mcp.as_str());
    let asm = get_json(format!("{base}/.well-known/oauth-authorization-server")).await;
    assert_eq!(asm["token_endpoint"], format!("{base}/oauth/token").as_str());

    let register = |uri: &str| {
        http.post(format!("{base}/oauth/register")).body(json!({"redirect_uris": [uri]}).to_string()).send()
    };
    assert_eq!(register(CLAUDE_CALLBACK).await.unwrap().status(), StatusCode::CREATED);
    assert_eq!(register("https://evil.example/cb").await.unwrap().status(), StatusCode::BAD_REQUEST);

    // Signs in through the provider and returns the code Claude would get.
    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let sign_in = async |user: &str, redirect_uri: &str| {
        let authorize = http
            .get(with_query(
                format!("{base}/oauth/authorize"),
                &[
                    ("response_type", "code"),
                    ("client_id", "mcp-client"),
                    ("redirect_uri", redirect_uri),
                    ("state", "claude-state"),
                    ("code_challenge", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"),
                    ("code_challenge_method", "S256"),
                ],
            ))
            .send()
            .await
            .unwrap();
        if authorize.status() != StatusCode::FOUND {
            return Err(authorize.status());
        }
        let upstream = authorize.headers()["location"].to_str().unwrap().to_owned();
        assert!(upstream.starts_with(&format!("{idp}/authorize?")));
        assert_eq!(query_param(&upstream, "redirect_uri"), format!("{base}/oauth/callback"));
        let callback = http
            .get(with_query(
                format!("{base}/oauth/callback"),
                &[("code", user), ("state", &query_param(&upstream, "state"))],
            ))
            .send()
            .await
            .unwrap();
        if callback.status() != StatusCode::FOUND {
            return Err(callback.status());
        }
        let back = callback.headers()["location"].to_str().unwrap().to_owned();
        assert!(back.starts_with(CLAUDE_CALLBACK));
        assert_eq!(query_param(&back, "state"), "claude-state");
        Ok(query_param(&back, "code"))
    };
    let token = async |form: &[(&str, &str)]| {
        let body = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(form).finish();
        let response = http
            .post(format!("{base}/oauth/token"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .unwrap();
        (response.status(), serde_json::from_str::<Value>(&response.text().await.unwrap()).unwrap())
    };

    assert_eq!(sign_in("alice", "https://evil.example/cb").await, Err(StatusCode::BAD_REQUEST));
    assert_eq!(sign_in("bob", CLAUDE_CALLBACK).await, Err(StatusCode::FORBIDDEN));
    assert_eq!(sign_in("mallory", CLAUDE_CALLBACK).await, Err(StatusCode::BAD_GATEWAY));

    let code = sign_in("alice", CLAUDE_CALLBACK).await.unwrap();
    let exchange = |verifier: &'static str| {
        let code = code.clone();
        async move {
            token(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", CLAUDE_CALLBACK),
                ("code_verifier", verifier),
            ])
            .await
        }
    };
    assert_eq!(exchange("wrong-verifier").await.1["error"], "invalid_grant");
    let (status, tokens) = exchange(verifier).await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    let access = tokens["access_token"].as_str().unwrap();
    // Alice signs in as the "full" client, with its allowlist.
    assert_eq!(tool_names(&mcp, access, &[]).await, ["http_get", "http_post", "http_put", "allowlist_info"]);
    // The header token keeps working next to OAuth.
    assert_eq!(tool_names(&mcp, GET_ONLY_TOKEN, &[]).await, ["http_get", "allowlist_info"]);

    let refresh = tokens["refresh_token"].as_str().unwrap();
    let (status, renewed) = token(&[("grant_type", "refresh_token"), ("refresh_token", refresh)]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tool_names(&mcp, renewed["access_token"].as_str().unwrap(), &[]).await.len(), 4);
    // A refresh token isn't an access token, and vice versa.
    assert_eq!(rpc_with(&mcp, "tools/list", json!({}), Some(refresh), &[]).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(token(&[("grant_type", "refresh_token"), ("refresh_token", access)]).await.1["error"], "invalid_grant");
}
