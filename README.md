<div align="center">

# ccextra

**Use models from different providers in Claude Code**

A local Anthropic Messages proxy: one port for Claude, OpenAI, Gemini and OAuth-based providers

<br>

[![License](https://img.shields.io/badge/License-MIT-black.svg?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.98+-black.svg?style=flat-square&logo=rust)](Cargo.toml)
[![Version](https://img.shields.io/badge/Version-2.0.0-black.svg?style=flat-square)](Cargo.toml)

**English** · [简体中文](README.zh-CN.md)

[Features](#features) · [Architecture](#architecture) · [Protocols](#protocol-matrix) · [Quick start](#quick-start) · [Running as a service](#running-as-a-service-macos) · [Configuration](#configuration) · [HTTP API](#http-api) · [OAuth](#oauth-providers) · [Development](#development)

</div>

---

ccextra sits between Claude Code (or any Anthropic Messages client) and your model providers. It accepts Anthropic Messages requests, picks an upstream by model alias, translates the request into that upstream's protocol, and returns Anthropic-shaped JSON or SSE. It runs as a single process on a single port.

## Features

| | |
| :--- | :--- |
| **Route by model** | Claude, OpenAI, Gemini and Antigravity upstreams share one port. The inbound `alias` is configured separately from the upstream model `name`. |
| **Request stabilization** | Normalizes tools, schemas and history to reduce incidental drift between turns, which helps upstream prompt caching (the actual hit rate still depends on the upstream). |
| **Capability adaptation** | Converts messages, tools and images per protocol; `models.json` clamps reasoning effort to what each model supports. |
| **OAuth providers** | Antigravity, xAI Grok and Codex: credential login, loading, refresh and dynamic model lists. |
| **Claude fingerprint lane** | `protocol: claude` and `anthropic_official` go out through wreq/BoringSSL by default (Bun-aligned TLS ClientHello, HTTP/1.1). |
| **Hot reload** | Saving `config.yaml` / `models.json`, or calling `POST /reload`, publishes a new config atomically. In-flight requests keep the old snapshot. |

## Architecture

```mermaid
flowchart LR
    CC["Claude Code"] --> P["ccextra"]
    P -->|claude| A["Anthropic Messages"]
    P -->|openai_chat| B["Chat Completions"]
    P -->|openai_responses| C["Responses"]
    P -->|gemini / antigravity| D["Gemini GenerateContent"]
```

Inbound requests are always Anthropic-shaped, and every response is converted back to the Anthropic format. See [docs/design.md](docs/design.md) for the design and [docs/glossary.md](docs/glossary.md) for terms.

## Protocol matrix

| `protocol` | Upstream API | Adaptation |
| :--- | :--- | :--- |
| `claude` | Anthropic Messages | Rewrites the model; for non-Claude models also sanitizes system / effort; response is passed through |
| `openai_chat` | Chat Completions | Messages, tools and images; Kimi thinking parameters and temperature constraints |
| `openai_responses` | Responses | `instructions` + `input`; reasoning replay, search-domain filtering |
| `gemini` | Gemini GenerateContent | Content blocks, tool results, schemas |
| `antigravity` | Cloud Code Assist | Gemini wrapper; tool names and output caps; connection pool enabled by default |
| `anthropic_official` | Anthropic Messages (official subscription) | Verbatim passthrough of the client's `Authorization` and request bytes; `alias == name`; no conversion, no rebuilt errors, no keepalive; `https://api.anthropic.com` only |

> **OAuth-backed providers**: xAI Grok and Codex are exposed as `openai_responses` providers. Codex requests automatically carry `Chatgpt-Account-Id` and use zstd request bodies, matching the official CLI.

<details>
<summary>Official Anthropic subscription passthrough (<code>anthropic_official</code>)</summary>

This lets Claude Code reach Anthropic through ccextra while still using its own subscription login. ccextra never stores or refreshes subscription credentials; it forwards the client's `Authorization` header verbatim to `api.anthropic.com`.

- **Run it as a separate instance**: e.g. on `127.0.0.1:8223`, with no `secret_key` and no `payload`, containing only this provider. A template is in [scripts/official/config.yaml.example](scripts/official/config.yaml.example). With `official_instance: on` in the main `config.yaml`, `./service.sh` creates and manages this instance for you (see [Running as a service](#running-as-a-service-macos)). An instance that has `secret_key` set authenticates first and rejects any key starting with `sk-ant-` with 401.
- **Claude Code side**: set only `ANTHROPIC_BASE_URL=http://127.0.0.1:8223`. Do not set `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY` or `apiKeyHelper`, otherwise the `Authorization` header is no longer the subscription login. A missing or blank `Authorization` gets a local 401; `x-api-key` is not forwarded.
- **Config rules** (checked at startup and on reload): `key` must be empty; `base_url` must be exactly `https://api.anthropic.com` (port empty or 443, no path, query, fragment or userinfo); no `metadata`; every model has `alias == name`, so `model` is never rewritten.
- **`claude-*` wildcard**: allowed only for `anthropic_official`, at most one per provider, must start with `claude-` and end with a single `*`. Exact entries win; other `claude-…` names hit the wildcard and are forwarded as-is; `claude-`, `claude-*` and `claude-**` return 404. `/v1/models` does not list wildcard entries.
- **Verbatim request**: the body is forwarded as raw bytes (no normalization, payload overrides, effort clamping or system sanitizing). Headers are forwarded as-is, including `Accept-Encoding`, except hop-by-hop headers, `host`, `content-length`, `x-api-key` and `x-ccextra-key`. `Content-Type` defaults to `application/json` only when missing. No beta flags or User-Agent are added.
- **Outbound TLS**: built like the `protocol: claude` fingerprint lane (wreq/BoringSSL, Bun ClientHello, HTTP/1.1 only) in its own connection pool.
- **Verbatim response**: upstream status, headers (minus hop-by-hop and `set-cookie`), error bodies and SSE bytes are returned unchanged: no `: keepalive`, no rebuilt errors, no synthetic `timeout_error` / `message_stop`, no 180s idle timeout.
- **No retries**: redirects are not followed; no retry, credential refresh or `base_url` rotation. Local errors: connect failure → 502; response-header timeout → 408 (streaming 60s, non-streaming 600s, `count_tokens` 60s); a non-`identity` inbound `Content-Encoding` → 415.
- `count_tokens` is passed through the same way; `logging.request_body` does not apply to this path.

</details>

## Quick start

### 1. Build

Requires Rust 1.98 or newer.

```bash
git clone https://github.com/knoxwh/ccextra.git
cd ccextra
cargo build --release      # or ./build.sh, which also copies the binary to ./ccextra
```

### 2. Configure

Copy [config.example.yaml](config.example.yaml) to `config.yaml` and edit it, or start from this minimal example:

```yaml
server:
  host: "127.0.0.1"
  port: 8222
  proxy_url: "direct"          # or http://, https://, socks5h:// proxy

providers:
  - name: upstream
    protocol: openai_responses
    base_url: https://example.com/v1
    key: sk-xxx                 # upstream API key
    prompt_cache_key: true
    models:
      - name: your-upstream-model
        alias: coding           # the model name Claude Code will use

normalize:
  enabled: true
  drift_detector: true

logging:
  level: info
  request_body: false

secret_key: "replace-with-your-local-key"
```

For `base_url`, include the version prefix for OpenAI protocols (e.g. `/v1`) but not `/responses` or `/chat/completions`. For the Claude protocol, omit `/v1`.

Optionally copy [models.json.example](models.json.example) to `models.json` to enable reasoning-effort clamping.

### 3. Start and connect Claude Code

```bash
./target/release/ccextra --config config.yaml
```

```bash
export ANTHROPIC_BASE_URL=http://127.0.0.1:8222
export ANTHROPIC_AUTH_TOKEN=replace-with-your-local-key   # the local secret_key, not the upstream key
claude --model coding
```

On first load, a plaintext `secret_key` is bcrypt-hashed and written back to `config.yaml`; clients keep using the plaintext value.

Check that it works:

```bash
curl http://127.0.0.1:8222/health
curl -H "Authorization: Bearer $ANTHROPIC_AUTH_TOKEN" http://127.0.0.1:8222/v1/models
```

Any other Anthropic Messages client can connect the same way: point its base URL at `http://127.0.0.1:8222` and send the local key as `x-api-key` or `Authorization: Bearer`.

## Running as a service (macOS)

The repo ships shell helpers that run `./ccextra` under a per-user LaunchAgent, so it keeps running after you close the terminal.

```bash
./service.sh start      # start (or keep running) the main instance on 8222
./service.sh stop
./service.sh restart
./service.sh status
./service.sh official-init   # prepare the 8223 official-passthrough directory only
```

| Script | Role |
| :--- | :--- |
| `build.sh` | `cargo build --release --locked`, then copies the binary to `./ccextra` (does not touch the running service) |
| `deploy.sh` | Build, stop the main instance, then `service.sh start` |
| `start.sh` / `stop.sh` / `restart.sh` | Manage the main 8222 instance only |
| `service.sh` | Unified entry: always manages 8222, plus the optional 8223 instance |

How it behaves:

- **No autostart at login.** The plist is installed under `~/Library/Application Support/ccextra/launchd/`, not `~/Library/LaunchAgents`, so you start it by hand with `./service.sh start`. `KeepAlive={SuccessfulExit=false}` restarts it only after a crash or non-zero exit. The LaunchAgent labels are defined in `start.sh` and `service.sh`.
- **Starter agent.** A `launchctl bootstrap` run from inside a GUI terminal app attaches the service to that app, so quitting the app would kill it. To avoid this, `scripts/macos/install-starter.sh` installs a small relay LaunchAgent in `~/Library/LaunchAgents/` (`RunAtLoad=false`, no KeepAlive, so it never runs at login) whose only job is to bootstrap the real service. After moving the repo, rerun `./service.sh start` to reinstall it. If macOS reports the service or starter as disabled (e.g. switched off in Login Items), the script stops and prints the `launchctl enable` command to run; it never re-enables anything on its own.
- **Logs** live in `logs/`: `ccextra.launchd.log` (stdout + stderr) and `ccextra.starter.log`, folded into dated files (`*.YYYY-MM-DD.log`) on each start.
- **Official passthrough instance.** The top-level `official_instance: on|off` in `config.yaml` (default `off`) is read only by `service.sh`. When `on`, `start`/`restart` also run `official-init` and start a second instance on `127.0.0.1:8223` from `../ccextra-official` (override with `CCEXTRA_OFFICIAL_DIR`). That directory is a disposable runtime directory: `official-init` creates it and `logs/`, keeps its binary in sync with `./ccextra`, and generates a missing `config.yaml` from [scripts/official/config.yaml.example](scripts/official/config.yaml.example) (mode 0600, `proxy_url` copied from the main `server.proxy_url`, never overwritten). When `off`, the 8223 instance is stopped and its plists removed. Details: [scripts/official/README.md](scripts/official/README.md).

On other platforms, run the binary directly or under your own process manager.

## Configuration

All fields are documented in [config.example.yaml](config.example.yaml). The most common ones:

| Field | Notes |
| :--- | :--- |
| `models[].alias` | Inbound model name. Must be unique across providers and must not collide with another model's `name`. `anthropic_official` requires `alias == name`. |
| provider `base_url` | A single URL or an array of fallback URLs (tried in order on network errors, 429 and 5xx) |
| provider `key` | Required and non-blank for every protocol except `anthropic_official`, where it must be empty |
| `server.proxy_url` / provider `proxy_url` | The provider value overrides the server value; one of them is required. `"direct"` / `"none"` means no proxy; `http`, `https` and `socks5h` are supported (`socks5` is rewritten to `socks5h`). Missing, empty or invalid values fail startup and reload. |
| `secret_key` | Local entry auth for `/v1/*`. Bcrypt-hashed on load. Clients send it as `x-api-key` or `Authorization: Bearer`. The plaintext must not start with `sk-ant-`. |
| `payload` | Glob-matched overrides for top-level request parameters, optionally scoped to a `protocol` |
| `prompt_cache_key` | Provider switch for `openai_chat` / `openai_responses`: injects the Claude Code session ID as `prompt_cache_key`; never overwrites a non-empty value |
| `models_file` | Reasoning-level table, default `models.json` next to the config. Missing file = no clamping. |
| `official_instance` | `on` / `off` (default `off`). Read only by `service.sh`; has no effect on the running process. Run `./service.sh start` or `restart` after changing it. |
| `antigravity_models` | Antigravity model allowlist (glob or exact names); default = all |
| `auth_dir` / `xai_auth_dir` / `codex_auth_dir` | OAuth credential directories; default `.cache/<provider>` next to the config file |

<details>
<summary>Advanced options</summary>

- `user_agents`: override the Claude CLI, Codex, Grok and Antigravity client identifiers.
- `logging.request_body`: write diagnostic request dumps under `logs/` next to the config file.
- Access log: one `INFO access …` line per `/v1/messages` request with `model`, `provider`, `protocol`, `upstream_model`, `stream`, `status`, `first_byte_ms` and `total_ms`. Headers, bodies and keys are never logged.
- Hot reload watches `config.yaml` and the `models.json` pinned at startup (150 ms debounce plus content hash). A reload atomically publishes providers, payload, normalize, auth, proxy, user agents, the reasoning table and refresh settings. A failed load leaves the current snapshot unchanged. `logging.level` needs a restart.
- `antigravity.connection-pool`: enabled by default (30s idle, 2 idle connections per host). Set `enabled: false` for short-lived connections, e.g. when rotating many credentials.

</details>

## HTTP API

| Endpoint | Auth | Purpose |
| :--- | :---: | :--- |
| `POST /v1/messages` | \* | Anthropic Messages → JSON / SSE |
| `POST /v1/messages/count_tokens` | \* | Claude upstreams return the upstream count; `anthropic_official` is passed through; others use recorded session usage (0 on miss) |
| `GET /v1/models` | \* | Model list in Anthropic format |
| `GET /health` | — | Returns `ok` (does not probe upstreams) |
| `POST /reload` | — | Validate and publish the config (same path as the file watcher) |

\* Required only when `secret_key` is set: send `x-api-key` or `Authorization: Bearer`.

```bash
curl -X POST http://127.0.0.1:8222/reload
# fields: published / reloaded / failed; only published=true means the snapshot was switched
```

<details>
<summary>Request pipeline and limits</summary>

Pipeline: auth → route → normalize → protocol conversion → payload override → upstream. `anthropic_official` is forwarded verbatim right after routing and skips the rest.

- **Compatibility**: OpenAI paths strip `required: null`; Chat maps schema-position `true` to `{}`; Gemini/Antigravity fill in `type: object`; blocked-content codes map to `refusal`; Antigravity neutralizes Claude Code identity sentences and sanitizes non-standard session headers.
- **Streaming**: Claude bodies are passed through; other protocols are converted to Anthropic SSE with a 10s `: keepalive`.
- **Retries**: 429 / 5xx / network errors rotate through the configured `base_url`s; once exhausted, ccextra fails fast and passes `Retry-After` through (for Antigravity 429/503 without the header, it is filled from the body's RetryInfo). An error on the first streaming frame is retried once internally.
- **Read limits**: success body 16 MiB, error body 256 KiB, 180s idle; OAuth / project / model-list reads have a 30s total timeout.
- **Claude headers**: allowed identity headers are kept; `anthropic-beta` is passed through by default.

</details>

## OAuth providers

```bash
./ccextra antigravity-login && ./ccextra antigravity-status
./ccextra xai-login         && ./ccextra xai-status
./ccextra codex-login       && ./ccextra codex-status
```

`*-login` commands accept `--auth-dir` and `--no-browser` (print the URL instead of opening a browser); Antigravity and Codex also accept `--callback-port`. `*-status` lists saved credentials without printing tokens.

| Provider | Login flow | Default credential dir | Refreshed | Notes |
| :--- | :--- | :--- | :--- | :--- |
| Antigravity | Browser OAuth (callback port 51121) | `.cache/antigravity` | 5 minutes before expiry | Model catalog refreshed in the background about every 3h |
| xAI Grok | Device code | `.cache/xai` | 5 minutes before expiry | Picked up by the startup scan |
| Codex | Browser PKCE (callback port 1455) | `.cache/codex` | 24 hours before expiry | ChatGPT subscription |

No manual provider entry is needed: on startup ccextra scans these directories and adds one provider per valid credential. After a successful login the CLI calls `POST /reload` on the `host`/`port` from `--config` (a failure is only a warning).

## Development

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

| Crate | Responsibility |
| :--- | :--- |
| `ccextra-cli` | CLI, startup, config loading and file watching |
| `ccextra-server` | HTTP server, OAuth, SSE, connection pools, TLS fingerprint lane |
| `ccextra-core` | IO-free logic: routing, normalization, protocol conversion, reasoning table |

Design notes: [docs/design.md](docs/design.md) · Glossary: [docs/glossary.md](docs/glossary.md)

## License

[MIT](LICENSE)
