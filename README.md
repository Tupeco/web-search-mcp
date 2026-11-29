# web-search-mcp

A small self-hosted MCP server, written in Rust, that makes HTTP requests for an AI agent such as a scheduled Claude task.

- **One tool per HTTP method:** `http_get`, `http_post`, `http_put`, `http_patch`, `http_delete`. Each tool can be allowed or blocked separately in Claude's connector settings.
- **URL allowlists per method:** set in the server config for each token. The connector URL can narrow them further.
- **No third party in the request path:** requests go from your server straight to the target site.
- **Private networks blocked by default:** the server refuses to reach loopback, LAN and cloud metadata addresses, so it can't be turned against your own host.

## Why

Claude's tool permissions work on whole tools: you can't allow a fetch tool for one URL only. With this server, the connector's tool permissions decide *which methods* the job can use, and the server decides *which URLs* each method can reach. The model can't change either one.

## How access is decided

A tool call goes through these checks in order:

1. **Connector permissions:** each tool can be allowed, made to need approval, or blocked in Claude's connector settings.
2. **Token:** the server only answers clients that send `Authorization: Bearer <token>`, with either a token listed in `config.toml` or an OAuth access token issued to a listed user (see [Sign-in with OpenID Connect](#sign-in-with-openid-connect)). Either one picks the `[[clients]]` entry whose allowlists apply.
3. **Server allowlist:** the patterns configured for that token and method.
4. **Client allowlist (optional):** patterns in the connector URL (`allow_get=…`) or in `X-Allow-*` headers. These can only narrow the server allowlist, never widen it.
5. **Network guard:** the resolved IP address must be public, unless `allow_private_networks` is set.

A method that's disabled by step 3 or 4 isn't listed as a tool at all. Every redirect target passes steps 3–5 again.

To see the lists in effect, ask Claude to run the `allowlist_info` tool. It shows each method's server and connector allowlists, where each is defined, and how to change it. Each `http_*` tool's description also lists its patterns and says where they were set.

## Setup (Docker behind nginx)

1. **Build the image** (on the server, or anywhere with Docker):

   ```sh
   docker build -t web-search-mcp .
   ```

2. **Create a token.** The server stores only the token's SHA-256.

   ```sh
   docker run --rm web-search-mcp gen-token
   ```

3. **Write the config.** Copy `config.example.toml` to `deploy/config.toml`, paste the `token_sha256`, and set the allowlists:

   ```toml
   [[clients]]
   name = "scheduled-job"
   token_sha256 = "…"

   [clients.allow]
   GET = ["https://example.com/status/*"]
   ```

4. **Run the container.** The compose file publishes the port on `127.0.0.1` only, read-only, with all capabilities dropped:

   ```sh
   docker compose -f deploy/docker-compose.yml up -d --build
   ```

   Check that it answers (on the server itself):

   ```sh
   curl -s http://127.0.0.1:8787/mcp -H "Authorization: Bearer $TOKEN" \
     -H 'Content-Type: application/json' -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
   ```

5. **Add the nginx location.** Put [`deploy/nginx.conf`](deploy/nginx.conf) inside your existing TLS `server` block and reload nginx. The snippet does two things:
   - It allows only Anthropic's published outbound range, `160.79.104.0/21` (see [IP addresses](https://platform.claude.com/docs/en/api/ip-addresses)). To test from elsewhere, add your own IP temporarily.
   - It proxies `/web-search/` to the container, stripping the prefix, so `https://<host>/web-search/mcp` reaches the server as `/mcp`.

6. **Add the connector in Claude.** In the **Add custom connector** dialog:
   - **URL:** `https://<host>/web-search/mcp`. Optionally, add a client-side allowlist with each pattern percent-encoded, such as `https://<host>/web-search/mcp?allow_get=https%3A%2F%2Fexample.com%2Fstatus%2F*`.
   - **Authentication:** **No sign-in**. The dialog may mark "Sign in now" as *Detected*, because the server answers unauthenticated requests with `401`. This server doesn't use OAuth.
   - **Request headers:** header `authorization`, value `Bearer <TOKEN>`, including `Bearer` and the space. Mark it required.

   Authentication settings can't be edited later. To change the token, remove the connector and add it again. According to Anthropic's docs, the name and URL (including any `allow_*` parameters) can be edited from the connector's three-dot menu.

   In the connector's tool permissions (Customize > Connectors), allow `http_get` without approval, so the unattended job can use it, and set anything else it doesn't need to **Blocked**. Then attach the connector to the scheduled task.

   If your dialog has no **Request headers** section (the feature is in beta), set `allow_token_in_url = true` and use `https://<host>/web-search/mcp/<TOKEN>` as the URL instead. Also uncomment `access_log off` in the nginx snippet, because the URL then carries the token.

To use OAuth sign-in instead of the request header, see [Sign-in with OpenID Connect](#sign-in-with-openid-connect).

The server logs one JSON line per event to stdout (`docker logs web-search-mcp`). For each request it logs the client name, method, URL without its query string, status, size and duration. It also logs denials with their reason, and rejected connections (an unknown token or a disallowed `Origin`). It never logs request or response bodies, headers, query strings or tokens.

## Configuration

`config.toml`. Set the path with `--config <path>` or `CONFIG`; `HOST` and `PORT` override `[listen]`. Unknown keys are rejected at startup, so a typo can't quietly disable a setting.

| Key | Default | Meaning |
| --- | --- | --- |
| `path` | `"/mcp"` | MCP endpoint path. |
| `allow_token_in_url` | `false` | Also accept the token as the last path segment (`/mcp/<token>`). This is a fallback for clients that can't send headers. |
| `allow_private_networks` | `false` | Allow requests to loopback, private, link-local, CGNAT/Tailscale and similar addresses. |
| `allowed_origins` | `[]` | Browser origins allowed to call the server. MCP clients normally don't send `Origin`. If connections fail and the log shows a rejected origin, add that origin here. |
| `user_agent` | `"web-search-mcp/<version>"` | Default `User-Agent` for outgoing requests. |
| `[listen] host`, `port` | `"127.0.0.1"`, `8787` | Listen address. The Docker image sets `HOST=0.0.0.0`. |
| `[limits] timeout_ms` | `30000` | Time limit for a whole request, including redirects and reading the body. |
| `[limits] max_download_bytes` | `5000000` | Maximum (decompressed) response bytes read. |
| `[limits] max_request_body_bytes` | `1000000` | Maximum request body the model can send. |
| `[limits] max_redirects` | `5` | Redirect limit (GET only). |
| `[limits] default_output_chars`, `max_output_chars` | `40000`, `200000` | Default and maximum `max_length` of a tool result. |
| `[limits] jq_timeout_ms` | `2000` | Wall-clock limit for one jq filter. The worker process is killed when it passes. |
| `[limits] jq_max_memory_bytes` | `268435456` | Address-space limit of the jq worker process (at least 32 MB). |
| `[limits] max_concurrent_jq` | `2` | jq workers that may run at once. Further filters wait up to `jq_timeout_ms` for a free slot. |
| `[presets.<name>]` | none | Saved `http_get` arguments: `url` (required), `extract`, `jq` and an optional `description` shown to the model. Names may use letters, digits, `_` and `-`. |
| `[oauth]` | none | Sign-in through an OpenID Connect provider: `public_url`, `issuer`, `client_id`, `client_secret`, `signing_secret` and optional `redirect_uris`. See [Sign-in with OpenID Connect](#sign-in-with-openid-connect). |
| `[[clients]]` | (required) | One entry per token or group of users: `name`, `token_sha256` and/or `users` (emails that may sign in through `[oauth]`), and an `[clients.allow]` table mapping `GET`, `POST`, `PUT`, `PATCH`, `DELETE` to lists of URL patterns. A method with no patterns is disabled. |

### Sign-in with OpenID Connect

For clients that sign in with OAuth, such as a Claude connector set to **Sign in**, the server acts as a small OAuth authorization server. It hands the login itself to an OpenID Connect provider (Google, Keycloak, Authentik, Auth0, …) and lets in only the users listed in the config:

1. At the provider, register a web application with the redirect URI `https://<host>/web-search/oauth/callback`. Note its client ID and secret.
2. Add the `[oauth]` section and list the users on a client. Each user signs in with that client's allowlists:

   ```toml
   [oauth]
   public_url = "https://<host>/web-search"  # external URL of the server, without /mcp
   issuer = "https://accounts.google.com"
   client_id = "…"
   client_secret = "…"
   signing_secret = "…"  # 32+ random characters, such as a token from `gen-token`

   [[clients]]
   name = "scheduled-job"
   users = ["you@example.com"]
   [clients.allow]
   GET = ["https://example.com/status/*"]
   ```

3. Add the two extra locations from [`deploy/nginx.conf`](deploy/nginx.conf). The browser of the person signing in opens `/oauth/authorize` and `/oauth/callback`, so these can't sit behind the Anthropic IP allowlist. The proxy must strip the `public_url` path prefix, as the snippet does: the server answers OAuth requests at `/oauth/…` and `/.well-known/…` only.
4. In Claude, add the connector with the URL `https://<host>/web-search/mcp`, set authentication to **Sign in** and the OAuth client to **Register automatically**. Claude registers itself and sends you through the provider's login.

How it works:

- **Allowed users:** the provider must report the email as verified (`email_verified`). It's compared case-insensitively with the `users` lists, and an email may appear in only one client.
- **Tokens:** access tokens last an hour and refresh tokens 90 days. Each refresh issues a new refresh token, so a job that runs at least every 90 days stays signed in. Tokens are signed with `signing_secret` and stored nowhere, so restarts don't sign anyone out.
- **Revoking access:** remove the user from `users`. Their tokens stop working at once. Changing `signing_secret` signs everyone out.
- **Redirects:** only `redirect_uris` may receive codes. The default is Claude's two callback URLs. For other clients, such as Claude Code, add their callback URLs.
- **Header tokens keep working:** a client can have both `token_sha256` and `users`.

### URL patterns

| Pattern | Matches |
| --- | --- |
| `https://example.com/page` | exactly that path, with any query string |
| `https://example.com/api/*` | everything under `/api/` (`*` matches any characters, including `/`) |
| `https://example.com/*` | the whole site over https on port 443 |
| `https://*.example.com/*` | any subdomain, but not `example.com` itself |
| `https://example.com:8443/*` | an explicit port (`:*` means any port) |
| `*://example.com/*` | http or https |
| `https://example.com/search?q=*` | when the pattern contains `?`, the query string must match too |
| `*` | any http(s) URL |

A pattern with no path, such as `https://example.com`, means `/` only. Patterns and requested URLs are normalized the same way with the WHATWG URL parser before matching. That means `..`, `%2e%2e`, backslashes, upper-case hosts, IPv4 shorthands and IDNs can't be used to slip past a pattern.

A requested URL is rejected outright if it contains any of:

- credentials (`user:pw@`)
- an encoded `/`, `\` or NUL in the path
- `..;` path segments

### Client-side allowlists

The client can send its own allowlist. A request has to match both the server rules for the token **and** the client rules. Once the client sends any client-side rule, methods it doesn't mention are disabled.

- **URL parameters:** `allow_get`, `allow_post`, `allow_put`, `allow_patch`, `allow_delete`, with one percent-encoded pattern per parameter (repeat the parameter for more).
- **Headers**, for clients that can send arbitrary headers, such as Claude Code: `X-Allow-Get`, `X-Allow-Post`, and so on, with patterns separated by spaces. Claude's connector dialog accepts only header names that Anthropic has approved, so use URL parameters there.

To manage allowlists entirely from the client side, give the token `GET = ["*"]` (or whichever methods it needs) on the server. Then a connector URL without `allow_get` allows any public URL.

### Claude Code CLI

```sh
claude mcp add --transport http web https://mcp.example.com/mcp \
  --header "Authorization: Bearer $TOKEN" --header "X-Allow-Get: https://example.com/status/*"
```

## Tools

`allowlist_info` takes no arguments and makes no web requests. It reports the allowlists in effect for the connection: the server list from `config.toml` and the connector list from the URL or headers, plus where and how to change each.

Every `http_*` tool takes these arguments:

- `url`: the absolute http(s) URL.
- `headers`: optional request headers. The server sets `Host`, `Content-Length`, `Connection`, `Transfer-Encoding` and `Accept-Encoding` itself.
- `format`: `raw` (the default) or `text`. `text` turns HTML into readable text with Markdown links.
- `max_length` and `offset`: read a long body in chunks. The result says which offset to request next.
- `include_headers`: return all response headers instead of only the key ones.

POST, PUT, PATCH and DELETE also take a `body` string. Without a `Content-Type` header, the body is sent as `application/json` if it parses as JSON, otherwise as `text/plain`.

`http_get` follows redirects. Each redirect target must pass the allowlist and the network guard, and `Authorization` and `Cookie` are dropped when a redirect leaves the original origin. The other methods return a 3xx response as-is and never retry a request.

### Structured data: `extract`, `jq` and `preset` (http_get)

Some pages embed all their data as JSON but are far too big to read whole, and some render in the browser and contain no data at all. For the first kind, `http_get` can pull the JSON out and filter it on the server, so the model gets back a few KB:

- `extract`: `next_data` parses `<script id="__NEXT_DATA__">` (Next.js), `json_ld` returns every `<script type="application/ld+json">` block as one array (schema.org, e.g. `JobPosting`), and `script:<css selector>` parses the text of the first matching element (e.g. `script:#__NUXT_DATA__`). A missing target or invalid JSON is an error, never the raw page. Invalid JSON-LD blocks are skipped with a note as long as one block is valid.
- `jq`: a jq filter applied to the extracted JSON, or, without `extract`, to a JSON response body. The output is pretty-printed JSON, and `max_length` / `offset` apply to it.
- `preset`: the name of a `[presets.<name>]` entry in `config.toml`, which supplies `url`, `extract` and `jq`. Arguments given in the call override the preset's. Presets whose URL the connection may not fetch are hidden, and a preset URL must pass the allowlist like any other. The available presets are listed in the `http_get` description (and the schema's `enum`), and in `allowlist_info`.

```toml
[presets.finitec_gigs]
description = "Open gigs at Finitec (rootsof.ai), compact"
url = "https://www.rootsof.ai/gigs"
extract = "next_data"
jq = '''
[.. | objects | select(has("gigs") and has("gigCategories")) | .gigs[]
 | select(.roots == false)
 | {id, published_at, title: (.description_en.title // .description_fi.title)}]
'''
```

Extraction needs the whole body, so a response cut off at `max_download_bytes` is an error. HTML is parsed with [lol_html](https://github.com/cloudflare/lol-html), a streaming parser (no DOM, no browser), on the blocking thread pool.

jq filters come from the model and are treated as untrusted. They are evaluated with [jaq](https://github.com/01mf02/jaq), a jq clone in Rust, in a child process of the server binary (`web-search-mcp jq-worker`), so a runaway filter can't exhaust the server's memory or stack. The child:

- starts with an empty environment, and `env` / `$ENV` are `{}` regardless;
- can't load jq modules or data files (`include` / `import`), and jaq has no file or network functions;
- runs under `RLIMIT_AS` (`jq_max_memory_bytes`), `RLIMIT_CPU`, `RLIMIT_NOFILE=3` (no new files or sockets), `RLIMIT_NPROC=0` (no new processes) and `RLIMIT_FSIZE=0`;
- is killed after `jq_timeout_ms`, and its output is capped at `max_download_bytes`.

Failures (syntax errors, timeouts, out of memory, recursion too deep) come back as tool errors; the server keeps serving other requests. `/proc/self/exe` is used to start the worker, so nothing extra is needed in the Docker image.

### Results

The result starts with the status line and the key headers, followed by the body. With `extract` or `jq`, the headers are left out (unless `include_headers` is set) and the body is the JSON. Bodies are decompressed (gzip, deflate or br) and decoded using the response charset. Binary bodies are not returned. An HTTP error status is a normal result. Denials, invalid arguments and network failures are tool errors.

## Security notes

- **Tokens:** they are 256-bit random values, and only their SHA-256 is stored. Use a separate token for each job.
- **OAuth:** `signing_secret` can create a valid token for any listed user, so keep it as secret as the provider's `client_secret`. Authorization codes expire after 2 minutes and need the PKCE verifier, but aren't single-use, because the server keeps no state.
- **Network guard:** the private-network check runs on the resolved IP address, and the connection goes to that same address, so DNS rebinding can't get around it. IPv4-mapped, NAT64 and 6to4 forms of private IPv4 addresses are blocked too. Environment proxy settings are ignored.
- **Not a filter for content:** an allowed page can still contain text that tries to steer the model (prompt injection). Keep POST, PUT, PATCH and DELETE allowlists as narrow as the job allows.
- **jq filters:** run in a sandboxed child process; see [Structured data](#structured-data-extract-jq-and-preset-http_get).
- **Protocol:** the server implements the stateless subset of MCP Streamable HTTP (JSON responses, no sessions, no server-sent events). That's all a tools-only server needs.

## Development

```sh
cargo test     # unit tests, plus end-to-end tests against local target servers
cargo clippy --all-targets
```
