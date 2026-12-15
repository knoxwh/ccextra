// 上游请求客户端 (双栈:默认 reqwest + Claude TLS fingerprint lane wreq/BoringSSL)
//
// 支持代理:全局 proxy 兜底 + 每 provider 覆盖。
// reqwest 按 (proxy, ant, no_redirect, scope) 缓存;指纹车道按 (proxy, no_redirect) 进 fp_clients;
// 官方透传用同一指纹构建、按代理键进 official_clients。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use ccextra_core::route::Protocol;
use reqwest::Client;

/// 连接池空闲淘汰(短于常见 NAT/LB 静默掐线窗口;流 chunk idle 180s 不是池寿命)。
pub(crate) const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
/// TCP keepalive 首探间隔:半开连接更快被内核发现(指纹 H1 无 h2 ping 时尤其有用)。
pub(crate) const TCP_KEEPALIVE: Duration = Duration::from_secs(30);
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 流式 / count_tokens 的 send() 上限(等到响应头)。60s:给 GPT max effort /
/// 代理攒首包留余量,仍避免无限挂死;流式之后的 chunk idle 走 STREAM_IDLE_TIMEOUT。
/// 无 Client::timeout,避免掐整条 SSE。
#[cfg(not(test))]
pub(crate) const SEND_TIMEOUT: Duration = Duration::from_secs(60);
/// 测试构建缩短到 3s:等响应头测试只需越过该值,不必真等 60s(生产值见上)。
#[cfg(test)]
pub(crate) const SEND_TIMEOUT: Duration = Duration::from_secs(3);
/// 非流式 send() 上限:上游生成完才回响应头,60s 会截断长生成并触发 URL 回退重发。
/// 600s 对齐 sub2api `gateway.response_header_timeout` 默认与 Anthropic SDK 10 分钟。
pub(crate) const NON_STREAM_SEND_TIMEOUT: Duration = Duration::from_secs(600);

/// 按是否流式选等响应头上限(见 [`SEND_TIMEOUT`] / [`NON_STREAM_SEND_TIMEOUT`])
pub(crate) fn header_wait(is_stream: bool) -> Duration {
    if is_stream {
        SEND_TIMEOUT
    } else {
        NON_STREAM_SEND_TIMEOUT
    }
}

/// 上游请求结果(默认 reqwest 或 Claude Bun 指纹 wreq)。
#[derive(Debug)]
pub struct UpstreamResponse {
    pub status: reqwest::StatusCode,
    pub body: UpstreamBody,
}

/// 双栈响应体:默认车道 reqwest,Claude TLS fingerprint lane (wreq/BoringSSL)。
#[derive(Debug)]
pub enum UpstreamBody {
    Reqwest(reqwest::Response),
    Wreq(wreq::Response),
}

impl UpstreamBody {
    pub fn headers(&self) -> &axum::http::HeaderMap {
        match self {
            Self::Reqwest(r) => r.headers(),
            Self::Wreq(r) => r.headers(),
        }
    }

    pub fn bytes_stream(
        self,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send>>
    {
        use futures::StreamExt;
        match self {
            Self::Reqwest(r) => Box::pin(
                r.bytes_stream()
                    .map(|item| item.map_err(std::io::Error::other)),
            ),
            Self::Wreq(r) => Box::pin(
                r.bytes_stream()
                    .map(|item| item.map_err(std::io::Error::other)),
            ),
        }
    }
}

/// 每个请求都要用到的流式头集合,避免在 request 里内联判断
/// (chat / responses 流式声明 SSE;claude 直通不掺头)
///
/// 流式请求显式声明 SSE 并禁止中间缓存复用响应。
fn stream_headers(protocol: Protocol, is_stream: bool) -> Vec<(&'static str, &'static str)> {
    if !is_stream || !matches!(protocol, Protocol::OpenAiChat | Protocol::OpenAiResponses) {
        return Vec::new();
    }
    vec![
        (reqwest::header::ACCEPT.as_str(), "text/event-stream"),
        (reqwest::header::CACHE_CONTROL.as_str(), "no-cache"),
    ]
}

/// 对齐 codex rust-v0.155.0 build_routing_hint_header 与 CPA b97f71da/dd3b657b:
/// ChatGPT 后端(Codex OAuth 订阅)Responses 请求携带 `model=<解析后模型>`,
/// body 存在非空 `service_tier` 时追加 `;tier=<值>`。必须在压缩前从最终
/// body 构造;入站同名头(操作员覆盖)由 extra_headers 后置覆盖。
fn codex_routing_hint(upstream_model: &str, body: &serde_json::Value) -> Option<String> {
    if !is_gpt_model(upstream_model) {
        return None;
    }
    let mut hint = format!("model={upstream_model}");
    if let Some(tier) = body.get("service_tier").and_then(|v| v.as_str()) {
        let tier = tier.trim();
        if !tier.is_empty() {
            hint.push_str(";tier=");
            hint.push_str(tier);
        }
    }
    Some(hint)
}

/// Responses 路由字段先发(对齐 codex ed0cc1a4ab)，不克隆大 input 或改动其余键序。
fn serialize_request_body(
    protocol: Protocol,
    body: &serde_json::Value,
) -> serde_json::Result<Vec<u8>> {
    use serde::ser::{SerializeMap, Serializer};
    let Some(object) = body
        .as_object()
        .filter(|_| matches!(protocol, Protocol::OpenAiResponses))
    else {
        return serde_json::to_vec(body);
    };
    let mut serializer = serde_json::Serializer::new(Vec::new());
    let mut map = serializer.serialize_map(Some(object.len()))?;
    for key in ["model", "stream", "service_tier"] {
        if let Some(value) = object.get(key) {
            map.serialize_entry(key, value)?;
        }
    }
    for (key, value) in object {
        if !matches!(key.as_str(), "model" | "stream" | "service_tier") {
            map.serialize_entry(key, value)?;
        }
    }
    map.end()?;
    Ok(serializer.into_inner())
}

/// codex 订阅请求体 zstd 压缩(对齐 codex prepare_encoded_json:level 3,
/// debug 记录压缩前后字节与耗时)。ccextra 的 codex extra_headers 由
/// messages.rs 新建仅含 chatgpt-account-id,不存在 Content-Encoding
/// 冲突路径,故省略 codex 的冲突报错守卫。
/// 同步 CPU 压缩放 spawn_blocking,避免占满 Tokio worker。
async fn compress_request_body(body: bytes::Bytes) -> anyhow::Result<bytes::Bytes> {
    tokio::task::spawn_blocking(move || {
        let started = std::time::Instant::now();
        let compressed = zstd::stream::encode_all(&body[..], 3)
            .map_err(|e| anyhow::anyhow!("zstd 压缩请求体失败: {e}"))?;
        tracing::debug!(
            pre_bytes = body.len(),
            post_bytes = compressed.len(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "codex 请求体 zstd 压缩"
        );
        Ok(bytes::Bytes::from(compressed))
    })
    .await
    .map_err(|e| anyhow::anyhow!("zstd 压缩任务失败: {e}"))?
}

/// 序列化(+可选 zstd)一次,供 URL 轮转 / 401 / unfit 重试复用同一份字节。
pub(crate) async fn encode_request_body(
    protocol: Protocol,
    body: &serde_json::Value,
    compress: bool,
) -> anyhow::Result<bytes::Bytes> {
    let body_bytes = bytes::Bytes::from(
        serialize_request_body(protocol, body)
            .map_err(|e| anyhow::anyhow!("序列化请求体失败: {e}"))?,
    );
    if compress {
        compress_request_body(body_bytes).await
    } else {
        Ok(body_bytes)
    }
}

/// 按协议取上游请求路径
///
/// 版本前缀约定(与 参考实现/OpenAI 一致):anthropic 协议 base_url 不含版本,路径带 /v1;
/// openai 协议 base_url 已含版本前缀(/v1 或 /v3 等),路径不带版本。
fn endpoint_path(protocol: Protocol, is_stream: bool) -> String {
    match protocol {
        Protocol::Claude => "/v1/messages".to_string(),
        Protocol::AnthropicOfficial => {
            tracing::error!("AnthropicOfficial 不应进入通用 endpoint_path");
            "/v1/messages".to_string()
        }
        Protocol::OpenAiChat => "/chat/completions".to_string(),
        Protocol::OpenAiResponses => "/responses".to_string(),
        Protocol::Gemini => {
            if is_stream {
                // 对齐 Gemini CLI / CPA / sub2api:流式必须 ?alt=sse
                "/v1beta/models/{model}:streamGenerateContent?alt=sse".to_string()
            } else {
                "/v1beta/models/{model}:generateContent".to_string()
            }
        }
    }
}

/// 把入站 query(不含 `?`)接到上游 path。Claude 直通保留 `?beta=true` 等。
/// path 已含 `?` 时用 `&` 拼接。
pub(crate) fn append_inbound_query(path: &str, query: Option<&str>) -> String {
    let Some(q) = query.map(str::trim).filter(|q| !q.is_empty()) else {
        return path.to_string();
    };
    if path.contains('?') {
        format!("{path}&{q}")
    } else {
        format!("{path}?{q}")
    }
}

/// Grok CLI 身份头常量
/// Token-Auth 对齐 grok-build GrokAuthCredentials (`xai-grok-cli`);
/// identifier/mode 对齐 sub2api ad05eda15 的官方交互式 CLI 抓包。
const GROK_TOKEN_AUTH: &str = "xai-grok-cli";
const GROK_CLIENT_IDENTIFIER: &str = "grok-pager";
const GROK_CLIENT_MODE: &str = "interactive";

/// 模型名是否为 GPT/Codex 模型(对齐 ccextra_core::convert::to_openai_responses::is_gpt_upstream)
pub(crate) fn is_gpt_model(upstream_model: &str) -> bool {
    ccextra_core::convert::to_openai_responses::is_gpt_upstream(upstream_model)
}

/// 模型名是否按 *grok* 匹配(大小写不敏感)
pub(crate) fn is_grok_model(upstream_model: &str) -> bool {
    upstream_model.to_ascii_lowercase().contains("grok")
}

/// grok chat/responses 出站头(会话语义对齐 grok-build，交互身份对齐 sub2api)
/// version/identifier/model-override 始终带; Token-Auth/mode/authenticateresponse
/// 仅官方 cli-chat-proxy host 在 request() 注入(对齐 grok-build inject_proxy_headers /
/// sub2api ApplyCLIProxyHeaders)。
/// conv-id 仅 session trim 非空才带,doom-loop 仅 responses;
/// 非 grok 或非 chat/responses 返回空(不发 req-id/session-id/agent-id/turn-idx)
fn grok_cli_headers(
    protocol: Protocol,
    upstream_model: &str,
    session_id: Option<&str>,
    grok_version: &str,
) -> Vec<(&'static str, String)> {
    if !matches!(protocol, Protocol::OpenAiChat | Protocol::OpenAiResponses)
        || !is_grok_model(upstream_model)
    {
        return Vec::new();
    }
    let mut headers = vec![
        ("x-grok-client-version", grok_version.to_string()),
        (
            "x-grok-client-identifier",
            GROK_CLIENT_IDENTIFIER.to_string(),
        ),
        ("x-grok-model-override", upstream_model.to_string()),
    ];
    if let Some(sid) = session_id
        && !sid.trim().is_empty()
    {
        // 原样发出;trim 只判断空,不改值
        headers.push(("x-grok-conv-id", sid.to_string()));
    }
    if matches!(protocol, Protocol::OpenAiResponses) {
        headers.push(("x-grok-doom-loop-check", "1024".to_string()));
        headers.push(("x-grok-exact-repetition-check", "64".to_string()));
    }
    headers
}

/// 按协议+模型取 User-Agent(对齐上游期望的客户端标识)
///
/// 仅 responses + *gpt* 用 Codex UA;chat 或 responses + *grok* 用 Grok CLI UA
/// (对齐 sub2api CLIUserAgent 的双组件 UA);其余用 claude-cli
/// 部分上游按 UA 分流缓存/特性,reqwest 默认 UA 会被识别为非官方客户端。
/// 从 Codex UA 取 Originator(首段 `/` 前);仅认官方名,否则回退 codex_cli_rs。
/// 对齐 sub2api PairCodexClientIdentity 的首段配套,避免 UA/Originator 错配 404。
fn codex_originator_from_ua(ua: &str) -> &str {
    let name = ua.split('/').next().unwrap_or("").trim();
    match name {
        "codex_cli_rs" | "codex-tui" => name,
        _ => "codex_cli_rs",
    }
}

fn user_agent(
    protocol: Protocol,
    upstream_model: &str,
    user_agents: &crate::http::UserAgentSet,
    inbound_user_agent: Option<&str>,
) -> String {
    if matches!(protocol, Protocol::AnthropicOfficial) {
        debug_assert!(false, "AnthropicOfficial 不应调用 user_agent");
        tracing::error!("AnthropicOfficial 不应调用 user_agent");
        return String::new();
    }
    if matches!(protocol, Protocol::Claude) {
        if let Some(value) = inbound_user_agent.filter(|value| !value.is_empty()) {
            return value.to_string();
        }
        return user_agents.claude_cli.to_string();
    }

    match protocol {
        Protocol::OpenAiResponses if is_gpt_model(upstream_model) => {
            user_agents.codex_tui.to_string()
        }
        Protocol::OpenAiChat | Protocol::OpenAiResponses if is_grok_model(upstream_model) => {
            format!(
                "grok-pager/{version} grok-shell/{version} ({}; {})",
                std::env::consts::OS,
                std::env::consts::ARCH,
                version = user_agents.grok_version
            )
        }
        _ => user_agents.claude_cli.to_string(),
    }
}

/// client 缓存键:(最终代理, 是否禁 redirect)
/// Claude TLS fingerprint lane 不进此表,见 `FpClientCacheKey` / `fp_clients`。
type ClientCacheKey = (String, bool);

/// Claude Bun 指纹车道缓存键:(代理, 是否禁 redirect)
type FpClientCacheKey = (String, bool);

/// 发起上游请求的参数包:避免按位置传十余个同类型 Option<&str> 错位
pub(crate) struct UpstreamRequest<'a> {
    pub base_url: &'a str,
    pub api_key: &'a str,
    pub protocol: Protocol,
    pub provider_proxy: Option<&'a str>,
    pub body_bytes: bytes::Bytes,
    pub body: &'a serde_json::Value,
    pub is_stream: bool,
    pub session_id: Option<&'a str>,
    pub thread_id: Option<&'a str>,
    pub extra_headers: &'a axum::http::HeaderMap,
    pub user_agents: &'a crate::http::UserAgentSet,
    pub inbound_user_agent: Option<&'a str>,
    pub query: Option<&'a str>,
}

#[cfg(test)]
impl<'a> UpstreamRequest<'a> {
    pub(crate) fn for_test(
        base_url: &'a str,
        api_key: &'a str,
        protocol: Protocol,
        body: &'a serde_json::Value,
        extra_headers: &'a axum::http::HeaderMap,
        user_agents: &'a crate::http::UserAgentSet,
    ) -> Self {
        Self {
            base_url,
            api_key,
            protocol,
            provider_proxy: None,
            body_bytes: bytes::Bytes::new(),
            body,
            is_stream: false,
            session_id: None,
            thread_id: None,
            extra_headers,
            user_agents,
            inbound_user_agent: None,
            query: None,
        }
    }
}

/// 默认车道 client(reqwest + rustls):`(代理键, 是否禁 redirect)` → 新 client,不缓存。
/// `UpstreamClient::client_for` 按键缓存它;回环指纹测试直接驱动它。
pub fn build_default_client(proxy_key: &str, no_redirect: bool) -> anyhow::Result<Client> {
    let mut builder = Client::builder()
        // gzip/br/deflate/zstd feature 开启后默认自动解压;Claude 直通会显式
        // 带 Accept-Encoding(见 claude_passthrough_headers),与解压能力对齐
        // 限制单个 host 最大空闲连接数，防毒化池
        .pool_max_idle_per_host(4)
        // 池空闲 45s;流 chunk idle 为服务当前设置 180s,不是池寿命。
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
        // 建连超时 10s，防 DNS/TLS 握手卡死
        .connect_timeout(CONNECT_TIMEOUT)
        // TCP 层探活,防死连接滞留/中间设备静默断
        .tcp_keepalive(TCP_KEEPALIVE)
        // 禁 Nagle:SSE 首帧/心跳/delta 都是小包,不等积压直接发,压 TTFT
        .tcp_nodelay(true)
        // HTTP/2 探活与空闲 Ping，防静默掉线(对齐 grok shared_http)
        // 优先协商 HTTP/2，谈不上再走 HTTP/1.1（reqwest 默认 ALPN）
        .http2_keep_alive_interval(std::time::Duration::from_secs(15))
        .http2_keep_alive_timeout(std::time::Duration::from_secs(5))
        .http2_keep_alive_while_idle(true);
    if no_redirect {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }
    if proxy_key == "direct" {
        builder = builder.no_proxy();
    } else {
        let proxy =
            reqwest::Proxy::all(proxy_key).map_err(|e| anyhow::anyhow!("解析上游代理失败: {e}"))?;
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .map_err(|e| anyhow::anyhow!("构建上游 HTTP client 失败: {e}"))
}

#[derive(Clone)]
pub struct UpstreamClient {
    global_proxy: Option<String>,
    clients: std::sync::Arc<Mutex<HashMap<ClientCacheKey, Client>>>,
    /// Claude protocol 指纹车道(wreq/BoringSSL),与 rustls 池隔离
    fp_clients: std::sync::Arc<Mutex<HashMap<FpClientCacheKey, wreq::Client>>>,
    /// 官方 Anthropic 透传独立池(Claude 指纹车道 wreq/BoringSSL,禁重定向,与 clients/fp_clients 隔离)
    official_clients: std::sync::Arc<Mutex<HashMap<String, wreq::Client>>>,
    #[cfg(test)]
    pub(crate) attempts: std::sync::Arc<Mutex<Vec<String>>>,
}

impl UpstreamClient {
    pub fn new(global_proxy: Option<String>) -> Self {
        Self {
            global_proxy,
            clients: std::sync::Arc::new(Mutex::new(HashMap::new())),
            fp_clients: std::sync::Arc::new(Mutex::new(HashMap::new())),
            official_clients: std::sync::Arc::new(Mutex::new(HashMap::new())),
            #[cfg(test)]
            attempts: Default::default(),
        }
    }

    /// 全局代理(供目录刷新等不经 upstream 的路径复用)
    pub fn global_proxy(&self) -> Option<&str> {
        self.global_proxy.as_deref()
    }

    /// 解析最终代理键:provider 覆盖 > 全局;都缺省或非法为错误(见 `ccextra_core::proxy`)。
    /// 启动与 /reload 已校验,这里是请求时兜底防线。
    pub(crate) fn resolve_proxy(&self, provider_proxy: Option<&str>) -> anyhow::Result<String> {
        ccextra_core::proxy::resolve_proxy(provider_proxy, self.global_proxy.as_deref())
            .map(|p| p.key().to_owned())
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// 暴露 resolve_proxy 供 crate 内测试断言(如 /reload 后全局代理是否生效)
    #[cfg(test)]
    pub(crate) fn resolve_proxy_for_test(&self, provider_proxy: Option<&str>) -> String {
        self.resolve_proxy(provider_proxy)
            .unwrap_or_else(|e| format!("error: {e}"))
    }

    /// 按最终代理取(或构建)client;缓存键为 (代理, 是否禁 redirect)。
    ///
    /// `no_redirect`:Codex 订阅请求(带 chatgpt-account-id 头)禁跟随 redirect。
    /// reqwest 跨 host redirect 只剥 Authorization/Cookie 类敏感头,自定义身份头
    /// (chatgpt-account-id / Session-Id / Originator)会原样转发到重定向目标,
    /// 泄漏订阅身份。对齐 codex CLI:带账号路由头的请求 redirect Policy::none()。
    pub(crate) fn client_for(&self, proxy_key: &str, no_redirect: bool) -> anyhow::Result<Client> {
        let cache_key: ClientCacheKey = (proxy_key.to_string(), no_redirect);
        let mut clients = self
            .clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(c) = clients.get(&cache_key) {
            return Ok(c.clone());
        }
        let client = build_default_client(proxy_key, no_redirect)?;
        clients.insert(cache_key, client.clone());
        Ok(client)
    }

    /// Claude Bun 指纹车道 client(wreq + BoringSSL),独立池。
    pub(crate) fn fp_client_for(
        &self,
        proxy_key: &str,
        no_redirect: bool,
    ) -> anyhow::Result<wreq::Client> {
        let cache_key: FpClientCacheKey = (proxy_key.to_string(), no_redirect);
        let mut clients = self
            .fp_clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(c) = clients.get(&cache_key) {
            return Ok(c.clone());
        }
        let client = crate::claude_tls_fp::build_fingerprint_client(proxy_key, no_redirect)?;
        clients.insert(cache_key, client.clone());
        Ok(client)
    }

    /// 官方 Anthropic 透传独立 client:与 `protocol: claude` 同一指纹构建(Bun ClientHello、
    /// 仅 HTTP/1.1),固定禁重定向;单独缓存,不碰 clients/fp_clients。
    pub(crate) fn official_client_for(&self, proxy_key: &str) -> anyhow::Result<wreq::Client> {
        let mut clients = self
            .official_clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(c) = clients.get(proxy_key) {
            return Ok(c.clone());
        }
        let client = crate::claude_tls_fp::build_fingerprint_client(proxy_key, true)?;
        clients.insert(proxy_key.to_string(), client.clone());
        Ok(client)
    }

    #[cfg(test)]
    pub(crate) fn fp_client_count(&self) -> usize {
        self.fp_clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    #[cfg(test)]
    pub(crate) fn official_client_count(&self) -> usize {
        self.official_clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Claude 指纹车道 POST JSON;stale 时丢缓存 Client 再建一次。
    /// count_tokens 等不走通用 `request()` 的 Claude 出口复用同款语义。
    pub(crate) async fn send_fp_json_with_stale_retry(
        &self,
        provider_proxy: Option<&str>,
        url: &str,
        user_agent: &str,
        bearer: &str,
        extra_headers: &axum::http::HeaderMap,
        body: &serde_json::Value,
    ) -> anyhow::Result<wreq::Response> {
        let proxy_key = self.resolve_proxy(provider_proxy)?;
        let mut stale_retried = false;
        loop {
            #[cfg(test)]
            self.attempts.lock().unwrap().push(url.to_owned());
            let client = self.fp_client_for(&proxy_key, false)?;
            let mut req = client
                .post(url)
                .header(wreq::header::USER_AGENT, user_agent)
                .bearer_auth(bearer);
            for (name, value) in extra_headers {
                req = req.header(name, value);
            }
            match send_with_timeout_wreq(req.json(body), SEND_TIMEOUT).await {
                Ok(resp) => return Ok(resp),
                Err(e) if !stale_retried && is_stale_connection(&e) => {
                    tracing::warn!(error = %e, "上游连接失效,丢缓存 Client 后重试一次");
                    self.drop_pooled_client(provider_proxy, Protocol::Claude, extra_headers);
                    stale_retried = true;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// stale 重试前丢掉缓存 Client,迫使重建空池,避免毒化连接再被借出。
    fn drop_pooled_client(
        &self,
        provider_proxy: Option<&str>,
        protocol: Protocol,
        extra_headers: &axum::http::HeaderMap,
    ) {
        // 官方路径不走 stale 重试与通用连接池丢弃(见 H3/G2)
        if matches!(protocol, Protocol::AnthropicOfficial) {
            tracing::error!("AnthropicOfficial 不应调用 drop_pooled_client");
            return;
        }
        // 代理无效时请求本身已失败,无缓存 Client 可丢
        let Ok(proxy_key) = self.resolve_proxy(provider_proxy) else {
            return;
        };
        if crate::claude_tls_fp::should_use_fingerprint_lane(matches!(protocol, Protocol::Claude)) {
            // 指纹车道 request_once_fp 固定 no_redirect=false
            let key: FpClientCacheKey = (proxy_key, false);
            self.fp_clients
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&key);
            return;
        }
        let no_redirect = extra_headers.contains_key("chatgpt-account-id");
        let key: ClientCacheKey = (proxy_key, no_redirect);
        self.clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&key);
    }

    /// 测试入口:自行编码 body 后委托 [`Self::request_encoded`]
    #[cfg(test)]
    pub(crate) async fn request(
        &self,
        mut req: UpstreamRequest<'_>,
    ) -> anyhow::Result<UpstreamResponse> {
        let compress = req.extra_headers.contains_key("chatgpt-account-id");
        req.body_bytes = encode_request_body(req.protocol, req.body, compress).await?;
        self.request_encoded(req).await
    }

    /// 发起上游请求,返回原始响应(字节或流由调用方决定)
    ///
    /// 使用已编码(及可选已压缩)的 body 字节;URL 轮转与业务重试应复用同一份。
    ///
    /// - `is_stream`:chat 链路流式时补 `Accept: text/event-stream` /
    ///   `Cache-Control: no-cache`
    /// - `session_id`:responses 链路发 `session-id` 头(对齐 cacheHelper,
    ///   值为 prompt_cache_key,上游按它做缓存亲和);grok 模型(chat/responses)
    ///   发 `x-grok-conv-id` 会话路由头(xAI 服务器缓存亲和)
    /// - `extra_headers`:Claude 直通为 [`crate::http::claude_passthrough_headers`] 最小透传头
    /// - `inbound_user_agent`:Claude 协议优先使用入站值,缺失时回退配置值
    /// - `query`:入站 URI query(不含 `?`);仅 Claude 直通接到 `/v1/messages`
    pub(crate) async fn request_encoded(
        &self,
        req: UpstreamRequest<'_>,
    ) -> anyhow::Result<UpstreamResponse> {
        let upstream_model = req.body.get("model").and_then(|v| v.as_str()).unwrap_or("");
        // 路由提示从压缩前的最终 body 构造(对齐 codex build_routing_hint_header)
        let routing_hint = if req.extra_headers.contains_key("chatgpt-account-id")
            && matches!(req.protocol, Protocol::OpenAiResponses)
        {
            codex_routing_hint(upstream_model, req.body)
        } else {
            None
        };
        match self
            .request_once(&req, upstream_model, routing_hint.as_deref())
            .await
        {
            Ok(resp) => Ok(resp),
            Err(e) if is_stale_connection(&e) => {
                tracing::warn!(error = %e, "上游连接失效,丢缓存 Client 后重试一次");
                self.drop_pooled_client(req.provider_proxy, req.protocol, req.extra_headers);
                self.request_once(&req, upstream_model, routing_hint.as_deref())
                    .await
            }
            Err(e) => Err(e),
        }
    }

    async fn request_once(
        &self,
        params: &UpstreamRequest<'_>,
        upstream_model: &str,
        routing_hint: Option<&str>,
    ) -> anyhow::Result<UpstreamResponse> {
        let UpstreamRequest {
            base_url,
            api_key,
            protocol,
            provider_proxy,
            ref body_bytes,
            body: _,
            is_stream,
            session_id,
            thread_id,
            extra_headers,
            user_agents,
            inbound_user_agent,
            query,
        } = *params;
        #[cfg(test)]
        self.attempts.lock().unwrap().push(base_url.to_owned());
        if matches!(protocol, Protocol::AnthropicOfficial) {
            tracing::error!("AnthropicOfficial 不应进入通用 request_once");
            anyhow::bail!("内部错误: AnthropicOfficial 不应进入通用 request_once");
        }
        let proxy_key = self.resolve_proxy(provider_proxy)?;
        // chatgpt-account-id 仅 Codex OAuth 订阅请求携带:禁 redirect + zstd 压缩标记
        let codex_subscription = extra_headers.contains_key("chatgpt-account-id");
        if crate::claude_tls_fp::should_use_fingerprint_lane(matches!(protocol, Protocol::Claude,))
        {
            return self.request_once_fp(params, &proxy_key).await;
        }
        let client = self.client_for(&proxy_key, codex_subscription)?;

        // Gemini 端点需要替换 {model} 占位符
        let endpoint = endpoint_path(protocol, is_stream);
        let endpoint = if matches!(protocol, Protocol::Gemini) {
            endpoint.replace("{model}", upstream_model)
        } else {
            endpoint
        };

        let endpoint = if matches!(protocol, Protocol::Claude) {
            append_inbound_query(&endpoint, query)
        } else {
            endpoint
        };
        let url = format!("{}{}", base_url.trim_end_matches('/'), endpoint);
        // 认证头按协议:Gemini 直连用 x-goog-api-key(对齐 CPA gemini_executor,
        // generativelanguage 不收 Bearer);其余 Bearer
        let ua = user_agent(protocol, upstream_model, user_agents, inbound_user_agent);
        let mut req = client.post(&url).header(reqwest::header::USER_AGENT, &ua);
        if matches!(protocol, Protocol::Gemini) {
            req = req.header("x-goog-api-key", api_key);
        } else {
            req = req.bearer_auth(api_key);
        }
        for (name, value) in stream_headers(protocol, is_stream) {
            req = req.header(name, value);
        }
        // responses 协议:Session-Id/Thread-Id 有则带;Originator 仅 *gpt*
        // Window-Id:有 thread 时发官方形态 `{thread_id}:0`(CPA/sub2api 只透传不自造)
        if matches!(protocol, Protocol::OpenAiResponses) {
            if let Some(sid) = session_id {
                req = req.header("Session-Id", sid);
            }
            if let Some(tid) = thread_id {
                req = req.header("Thread-Id", tid);
                if is_gpt_model(upstream_model) {
                    req = req.header("X-Codex-Window-Id", format!("{tid}:0"));
                }
            }
            if is_gpt_model(upstream_model) {
                req = req.header("Originator", codex_originator_from_ua(&ua));
                if let Some(hint) = routing_hint {
                    req = req.header("X-Codex-Routing-Hint", hint);
                }
            }
        }

        // grok 模型:CLI 身份头 + conv-id +(仅 responses) doom-loop
        let grok_headers = grok_cli_headers(
            protocol,
            upstream_model,
            session_id,
            &user_agents.grok_version,
        );
        if !grok_headers.is_empty() {
            // 对齐 grok-build inject_proxy_headers / sub2api ApplyCLIProxyHeaders:
            // Token-Auth、client-mode、authenticateresponse 仅官方 cli-chat-proxy host。
            if reqwest::Url::parse(&url).is_ok_and(|parsed| {
                parsed
                    .host_str()
                    .is_some_and(|host| host.eq_ignore_ascii_case("cli-chat-proxy.grok.com"))
            }) {
                req = req.header("X-XAI-Token-Auth", GROK_TOKEN_AUTH);
                req = req.header("x-grok-client-mode", GROK_CLIENT_MODE);
                req = req.header("x-authenticateresponse", "authenticate-response");
            }
            tracing::debug!(
                session_id = ?session_id,
                upstream_model = upstream_model,
                protocol = ?protocol,
                "upstream.rs grok 头注入"
            );
        }
        for (name, value) in grok_headers {
            req = req.header(name, value);
        }

        for (name, value) in extra_headers {
            req = req.header(name, value);
        }
        // 已编码字节直接发送(对齐 codex prepare_body_for_send:补 Content-Type,
        // Bytes clone 零拷贝);仅 Responses 顶层路由键前置，字段值不变
        // codex 订阅请求 body 已在 request() 内 zstd 压缩,声明编码
        if codex_subscription {
            req = req.header(reqwest::header::CONTENT_ENCODING, "zstd");
        }
        let req = req
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(bytes::Bytes::clone(body_bytes));
        let resp = send_with_timeout(req, header_wait(is_stream)).await?;

        let status = resp.status();
        Ok(UpstreamResponse {
            status,
            body: UpstreamBody::Reqwest(resp),
        })
    }

    /// Claude TLS fingerprint lane (wreq/BoringSSL):仅 Protocol::Claude messages 路径。
    async fn request_once_fp(
        &self,
        params: &UpstreamRequest<'_>,
        proxy_key: &str,
    ) -> anyhow::Result<UpstreamResponse> {
        let client = self.fp_client_for(proxy_key, false)?;
        let endpoint = append_inbound_query("/v1/messages", params.query);
        let url = format!("{}{}", params.base_url.trim_end_matches('/'), endpoint);
        let ua = user_agent(
            Protocol::Claude,
            "",
            params.user_agents,
            params.inbound_user_agent,
        );
        let mut req = client
            .post(&url)
            .header(wreq::header::USER_AGENT, ua)
            .bearer_auth(params.api_key);
        for (name, value) in params.extra_headers {
            req = req.header(name, value);
        }
        let resp = send_with_timeout_wreq(
            req.header(wreq::header::CONTENT_TYPE, "application/json")
                .body(bytes::Bytes::clone(&params.body_bytes)),
            header_wait(params.is_stream),
        )
        .await?;
        let status = resp.status();
        Ok(UpstreamResponse {
            status,
            body: UpstreamBody::Wreq(resp),
        })
    }
}

/// 出站头 scrub(wreq 指纹车道):与 `scrub_outbound_request_headers` 同语义。
///
/// - `Content-Type`:折叠为单一 `application/json`(丢 charset 等)。
/// - `Accept`:缺省或 `*/*` → `application/json`;多值保留首个。
/// - 多值 `User-Agent`:保留首个。
fn scrub_outbound_request_headers_wreq(req: &mut wreq::Request) {
    use wreq::header::{ACCEPT, CONTENT_TYPE, HeaderValue, USER_AGENT};

    if req.headers().contains_key(CONTENT_TYPE) {
        // 有意规范为裸 application/json(丢 charset 等),与显式声明一致
        req.headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }

    let accept_count = req.headers().get_all(ACCEPT).iter().count();
    if accept_count == 0 {
        req.headers_mut()
            .insert(ACCEPT, HeaderValue::from_static("application/json"));
    } else if accept_count > 1 {
        let first = req.headers().get(ACCEPT).expect("accept present").clone();
        req.headers_mut().insert(ACCEPT, first);
    }
    // 单值或折叠后的首值若仍是 */*,视同缺省
    if req.headers().get(ACCEPT).and_then(|v| v.to_str().ok()) == Some("*/*") {
        req.headers_mut()
            .insert(ACCEPT, HeaderValue::from_static("application/json"));
    }

    let ua_count = req.headers().get_all(USER_AGENT).iter().count();
    if ua_count > 1 {
        let first = req
            .headers()
            .get(USER_AGENT)
            .expect("user-agent present")
            .clone();
        req.headers_mut().insert(USER_AGENT, first);
    }
}

pub(crate) async fn send_with_timeout_wreq(
    request: wreq::RequestBuilder,
    wait: Duration,
) -> anyhow::Result<wreq::Response> {
    let (client, built) = request.build_split();
    let mut built = built.map_err(|e| anyhow::anyhow!("构建 fingerprint 上游请求失败: {e}"))?;
    scrub_outbound_request_headers_wreq(&mut built);
    match tokio::time::timeout(wait, client.execute(built)).await {
        Ok(Ok(resp)) => Ok(resp),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Err(anyhow::anyhow!("上游请求超时 ({}s)", wait.as_secs())),
    }
}

/// 出站头 scrub:去掉 reqwest 叠头/默认多余头,保留鉴权与协议必需头。
///
/// - `Content-Type`:RequestBuilder::header 是 append;透传+显式声明会双头,
///   一律折叠为单一 `application/json`(本路径 body 均为 JSON;有意丢掉
///   charset 等参数,与上游显式声明对齐)。
/// - `Accept`:缺省或 `*/*` → `application/json`;SSE / 入站透传的非 `*/*` Accept 原样保留。
/// - 多值 `Accept` / `User-Agent`:保留首个,去掉叠出来的重复项。
fn scrub_outbound_request_headers(req: &mut reqwest::Request) {
    use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderValue, USER_AGENT};

    if req.headers().contains_key(CONTENT_TYPE) {
        // 有意规范为裸 application/json(丢 charset 等),与显式声明一致
        req.headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }

    let accept_count = req.headers().get_all(ACCEPT).iter().count();
    if accept_count == 0 {
        req.headers_mut()
            .insert(ACCEPT, HeaderValue::from_static("application/json"));
    } else if accept_count > 1 {
        let first = req.headers().get(ACCEPT).expect("accept present").clone();
        req.headers_mut().insert(ACCEPT, first);
    }
    // 单值或折叠后的首值若仍是 */*,视同缺省
    if req.headers().get(ACCEPT).and_then(|v| v.to_str().ok()) == Some("*/*") {
        req.headers_mut()
            .insert(ACCEPT, HeaderValue::from_static("application/json"));
    }

    let ua_count = req.headers().get_all(USER_AGENT).iter().count();
    if ua_count > 1 {
        let first = req
            .headers()
            .get(USER_AGENT)
            .expect("user-agent present")
            .clone();
        req.headers_mut().insert(USER_AGENT, first);
    }
}

/// send() 等到响应头,上限 `wait`(流式 60s / 非流 600s,见 [`header_wait`])。
/// 流式之后读 body 走 chunk idle,不套 Client::timeout。
/// 发送前 scrub 出站头(双 Content-Type / 默认 Accept: */* 等)。
pub(crate) async fn send_with_timeout(
    request: reqwest::RequestBuilder,
    wait: Duration,
) -> anyhow::Result<reqwest::Response> {
    let (client, built) = request.build_split();
    let mut built = built.map_err(|e| anyhow::anyhow!("构建上游请求失败: {e}"))?;
    scrub_outbound_request_headers(&mut built);
    match tokio::time::timeout(wait, client.execute(built)).await {
        Ok(Ok(resp)) => Ok(resp),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Err(anyhow::anyhow!("上游请求超时 ({}s)", wait.as_secs())),
    }
}

/// 连接失效:立即额外尝试一次,不耗 3s 重试预算。
/// send()/等响应头 SEND_TIMEOUT 不走这里,避免真慢被放大成双倍空等。
/// 普通建连失败/建连超时(reqwest/wreq is_timeout)不是死连接:不得进入内部
/// 快速重试(否则单 URL 建连超时被放大成约 20s),交给外层 URL fallback。
fn is_stale_connection(err: &anyhow::Error) -> bool {
    let (is_connect, is_timeout) = if let Some(e) = err.downcast_ref::<reqwest::Error>() {
        (e.is_connect(), e.is_timeout())
    } else if let Some(e) = err.downcast_ref::<wreq::Error>() {
        (e.is_connect(), e.is_timeout())
    } else {
        (false, false)
    };
    // wreq 提供显式 connection-reset 标志时,即使 Display 不含 "reset" 也按 stale 处理
    // (仍受 connect/timeout 优先否决约束)。
    if !is_connect
        && !is_timeout
        && let Some(e) = err.downcast_ref::<wreq::Error>()
        && e.is_connection_reset()
    {
        return true;
    }
    stale_by_classification(is_connect, is_timeout, err)
}

/// 分类优先级:显式 connect/timeout 标志先判——建连失败/建连超时一律非
/// stale,即使消息含 reset 字样;其余沿错误链匹配复用连接死亡特征。
/// reqwest 的 Display 不含 source,须遍历整条错误链找 hyper/io 层消息。
fn stale_by_classification(is_connect: bool, is_timeout: bool, err: &anyhow::Error) -> bool {
    if is_connect || is_timeout {
        return false;
    }
    err.chain().any(|cause| {
        let msg = cause.to_string().to_ascii_lowercase();
        msg.contains("connection reset")
            || msg.contains("broken pipe")
            || msg.contains("connection closed")
            || msg.contains("error 54")
            || msg.contains("error 32")
            || msg.contains("error 104")
    })
}

impl Default for UpstreamClient {
    fn default() -> Self {
        Self::new(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_codex_originator_from_ua() {
        assert_eq!(
            codex_originator_from_ua("codex_cli_rs/0.162.1 (Mac OS; arm64)"),
            "codex_cli_rs"
        );
        assert_eq!(
            codex_originator_from_ua("codex-tui/0.154.0 (Mac OS; arm64) iTerm"),
            "codex-tui"
        );
        assert_eq!(codex_originator_from_ua("other/1.0"), "codex_cli_rs");
        assert_eq!(codex_originator_from_ua(""), "codex_cli_rs");
    }

    #[test]
    fn test_endpoint_path_routing() {
        assert_eq!(endpoint_path(Protocol::Claude, false), "/v1/messages");
        assert_eq!(
            endpoint_path(Protocol::OpenAiChat, false),
            "/chat/completions"
        );
        assert_eq!(
            endpoint_path(Protocol::OpenAiResponses, false),
            "/responses"
        );
        assert_eq!(
            endpoint_path(Protocol::Gemini, false),
            "/v1beta/models/{model}:generateContent"
        );
        assert_eq!(
            endpoint_path(Protocol::Gemini, true),
            "/v1beta/models/{model}:streamGenerateContent?alt=sse"
        );
    }

    #[test]
    fn test_append_inbound_query() {
        assert_eq!(
            append_inbound_query("/v1/messages", Some("beta=true")),
            "/v1/messages?beta=true"
        );
        assert_eq!(
            append_inbound_query("/v1/messages", Some("")),
            "/v1/messages"
        );
        assert_eq!(append_inbound_query("/v1/messages", None), "/v1/messages");
        assert_eq!(
            append_inbound_query(
                "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
                Some("beta=true")
            ),
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse&beta=true"
        );
        assert_eq!(
            append_inbound_query("/v1/messages", Some("  beta=true  ")),
            "/v1/messages?beta=true"
        );
    }

    #[test]
    fn test_claude_user_agent_prefers_inbound_value() {
        use std::sync::Arc;
        let uas = crate::http::UserAgentSet {
            claude_cli: Arc::new("configured-agent".to_string()),
            codex_tui: Arc::new("codex".to_string()),
            grok_version: Arc::new("1.0.5".to_string()),
        };
        assert_eq!(
            user_agent(
                Protocol::Claude,
                "claude-opus-5",
                &uas,
                Some("inbound-agent")
            ),
            "inbound-agent"
        );
        assert_eq!(
            user_agent(Protocol::Claude, "claude-opus-5", &uas, Some("")),
            "configured-agent"
        );
        assert_eq!(
            user_agent(Protocol::Claude, "claude-opus-5", &uas, None),
            "configured-agent"
        );
    }

    #[test]
    fn test_user_agent_per_protocol() {
        use std::sync::Arc;
        let uas = crate::http::UserAgentSet {
            claude_cli: Arc::new("claude-cli/2.1.258".to_string()),
            codex_tui: Arc::new("codex_cli_rs/0.153.3 (Mac OS 26.6.2; arm64)".to_string()),
            grok_version: Arc::new("1.0.5".to_string()),
        };
        const CLAUDE_CLI: &str = "claude-cli/2.1.258";
        const CODEX_CLI: &str = "codex_cli_rs/0.153.3 (Mac OS 26.6.2; arm64)";
        assert_eq!(
            user_agent(Protocol::OpenAiChat, "gpt-5.6-terra", &uas, None),
            CLAUDE_CLI
        );
        assert_eq!(
            user_agent(Protocol::OpenAiResponses, "gpt-5.6-terra", &uas, None),
            CODEX_CLI
        );
        assert_eq!(
            user_agent(Protocol::OpenAiResponses, "GPT-5.6-sol", &uas, None),
            CODEX_CLI
        );
        assert_eq!(
            user_agent(Protocol::OpenAiResponses, "openai/gpt-5.6", &uas, None),
            CODEX_CLI
        );
        let grok_ua = user_agent(Protocol::OpenAiResponses, "grok-4.6", &uas, None);
        assert!(grok_ua.starts_with("grok-pager/1.0.5 grok-shell/1.0.5 ("));
        assert_eq!(
            user_agent(Protocol::OpenAiChat, "grok-4.6", &uas, None),
            grok_ua
        );
        assert_eq!(
            user_agent(Protocol::OpenAiChat, "Grok-4.6", &uas, None),
            grok_ua
        );
        assert_eq!(
            user_agent(Protocol::OpenAiChat, "GPT-4", &uas, None),
            CLAUDE_CLI
        );
        assert!(grok_ua.contains(std::env::consts::OS));
        assert!(grok_ua.contains(std::env::consts::ARCH));
        assert_eq!(
            user_agent(Protocol::Claude, "claude-opus-5", &uas, None),
            CLAUDE_CLI
        );
        assert!(is_gpt_model("gpt-5.6-terra"));
        assert!(is_gpt_model("ck-gpt-5.6"));
        assert!(is_gpt_model("openai/GPT-5"));
        assert!(is_gpt_model("codex-mini"));
        assert!(is_gpt_model("o3-mini"));
        assert!(is_gpt_model("o1-preview"));
        assert!(!is_gpt_model("grok-4.6"));
        assert!(!is_gpt_model("claude-opus-5"));
        assert!(is_grok_model("grok-4.6"));
        assert!(is_grok_model("Grok-4.6"));
        assert!(!is_grok_model("gpt-5.6"));
    }

    fn grok_header_map(
        protocol: Protocol,
        model: &str,
        session: Option<&str>,
    ) -> std::collections::HashMap<String, String> {
        grok_cli_headers(protocol, model, session, "1.0.5")
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect()
    }

    fn assert_identity(h: &std::collections::HashMap<String, String>, model: &str) {
        // Token-Auth / client-mode 走 host gate,不在 grok_cli_headers 里
        assert!(!h.contains_key("X-XAI-Token-Auth"));
        assert!(!h.contains_key("x-grok-client-mode"));
        assert_eq!(
            h.get("x-grok-client-version").map(String::as_str),
            Some("1.0.5")
        );
        assert_eq!(
            h.get("x-grok-client-identifier").map(String::as_str),
            Some("grok-pager")
        );
        assert_eq!(
            h.get("x-grok-model-override").map(String::as_str),
            Some(model)
        );
        assert!(!h.contains_key("x-grok-req-id"));
        assert!(!h.contains_key("x-grok-session-id"));
        assert!(!h.contains_key("x-grok-agent-id"));
        assert!(!h.contains_key("x-grok-turn-idx"));
    }

    #[test]
    fn test_grok_cli_headers_chat_has_identity_no_doom_loop() {
        let h = grok_header_map(Protocol::OpenAiChat, "grok-4.6", Some("sess-abc"));
        assert_identity(&h, "grok-4.6");
        assert_eq!(
            h.get("x-grok-conv-id").map(String::as_str),
            Some("sess-abc")
        );
        assert!(!h.contains_key("x-grok-doom-loop-check"));
    }

    #[test]
    fn test_grok_cli_headers_responses_has_doom_loop() {
        let h = grok_header_map(Protocol::OpenAiResponses, "grok-4.6", Some("sess-abc"));
        assert_identity(&h, "grok-4.6");
        assert_eq!(
            h.get("x-grok-conv-id").map(String::as_str),
            Some("sess-abc")
        );
        assert_eq!(
            h.get("x-grok-doom-loop-check").map(String::as_str),
            Some("1024")
        );
        assert_eq!(
            h.get("x-grok-exact-repetition-check").map(String::as_str),
            Some("64")
        );
    }

    #[test]
    fn test_grok_cli_headers_chat_gpt_empty() {
        assert!(grok_cli_headers(Protocol::OpenAiChat, "gpt-4", Some("sess"), "1.0.5").is_empty());
        assert!(
            grok_cli_headers(
                Protocol::OpenAiResponses,
                "gpt-5.6-terra",
                Some("sess"),
                "1.0.5"
            )
            .is_empty()
        );
        assert!(grok_cli_headers(Protocol::Claude, "grok-4.6", Some("sess"), "1.0.5").is_empty());
        assert!(grok_cli_headers(Protocol::Gemini, "grok-4.6", Some("sess"), "1.0.5").is_empty());
    }

    #[test]
    fn test_grok_cli_headers_empty_session_omits_conv_id() {
        for session in [None, Some(""), Some("   ")] {
            let h = grok_header_map(Protocol::OpenAiChat, "grok-4.6", session);
            assert_identity(&h, "grok-4.6");
            assert!(!h.contains_key("x-grok-conv-id"));
            assert!(h.contains_key("x-grok-client-version"));
        }
    }

    #[test]
    fn test_grok_cli_headers_conv_id_is_raw_not_uuid() {
        let raw = "user_session_not-a-uuid";
        let h = grok_header_map(Protocol::OpenAiChat, "Grok-4.6", Some(raw));
        assert_eq!(h.get("x-grok-conv-id").map(String::as_str), Some(raw));
        let padded = "  sess-abc  ";
        let h = grok_header_map(Protocol::OpenAiChat, "grok-4.6", Some(padded));
        assert_eq!(h.get("x-grok-conv-id").map(String::as_str), Some(padded));
    }

    #[test]
    fn test_grok_cli_headers_empty_model_skips_override() {
        // 空模型名不含 grok,整组头都不发(override 无从谈起)
        assert!(grok_cli_headers(Protocol::OpenAiChat, "", Some("sess"), "1.0.5").is_empty());
    }

    #[tokio::test]
    async fn grok_authenticate_response_is_limited_to_official_host() {
        use crate::test_support::spawn_captured_server;
        for (host, protocol, model, expected) in [
            (
                "cli-chat-proxy.grok.com",
                Protocol::OpenAiChat,
                "grok-4.7",
                Some("authenticate-response"),
            ),
            (
                "CLI-CHAT-PROXY.GROK.COM",
                Protocol::OpenAiResponses,
                "grok-4.7",
                Some("authenticate-response"),
            ),
            ("api.x.ai", Protocol::OpenAiResponses, "grok-4.7", None),
            (
                "cli-chat-proxy.grok.com.example.com",
                Protocol::OpenAiResponses,
                "grok-4.7",
                None,
            ),
            (
                "cli-chat-proxy.grok.com",
                Protocol::OpenAiResponses,
                "gpt-5",
                None,
            ),
            // Protocol::Claude 走 fingerprint 车道(无 reqwest resolve),不进本表;
            // 空头已由 test_grok_cli_headers_chat_gpt_empty 覆盖。
        ] {
            let (server, captured) = spawn_captured_server(
                &endpoint_path(protocol, false),
                axum::http::StatusCode::OK,
                "{}",
            )
            .await;
            let addr: std::net::SocketAddr =
                server.url.trim_start_matches("http://").parse().unwrap();
            let client = UpstreamClient::new(Some("direct".into()));
            client.clients.lock().unwrap().insert(
                ("direct".into(), false),
                Client::builder()
                    .no_proxy()
                    .resolve(&host.to_ascii_lowercase(), addr)
                    .build()
                    .unwrap(),
            );
            let url = format!("http://{host}:{}", addr.port());
            let body = serde_json::json!({"model": model});
            let extra = axum::http::HeaderMap::new();
            let uas = mock_user_agents();
            let mut req = UpstreamRequest::for_test(&url, "sk-test", protocol, &body, &extra, &uas);
            req.provider_proxy = Some("direct");
            let result = client.request(req).await.unwrap();
            assert_eq!(result.status, axum::http::StatusCode::OK);
            assert_eq!(
                captured.header("x-authenticateresponse").as_deref(),
                expected,
                "authenticateresponse {host} {protocol:?} {model}"
            );
            let expect_proxy = expected.is_some();
            assert_eq!(
                captured.header("x-xai-token-auth").as_deref(),
                expect_proxy.then_some("xai-grok-cli"),
                "Token-Auth {host} {protocol:?} {model}"
            );
            assert_eq!(
                captured.header("x-grok-client-mode").as_deref(),
                expect_proxy.then_some("interactive"),
                "client-mode {host} {protocol:?} {model}"
            );
            if expect_proxy {
                assert_eq!(
                    captured.header("x-grok-client-version").as_deref(),
                    Some("1.0.5")
                );
                assert_eq!(
                    captured.header("x-grok-client-identifier").as_deref(),
                    Some("grok-pager")
                );
            }
        }
    }

    #[test]
    fn test_stream_headers_chat_and_responses() {
        let chat = stream_headers(Protocol::OpenAiChat, true);
        assert_eq!(
            chat,
            vec![
                (reqwest::header::ACCEPT.as_str(), "text/event-stream"),
                (reqwest::header::CACHE_CONTROL.as_str(), "no-cache"),
            ]
        );
        assert_eq!(stream_headers(Protocol::OpenAiResponses, true), chat);
    }

    #[test]
    fn test_stream_headers_absent_for_non_stream_and_claude() {
        assert!(stream_headers(Protocol::OpenAiChat, false).is_empty());
        assert!(stream_headers(Protocol::OpenAiResponses, false).is_empty());
        // claude 直通字节原样转发,不掺头
        assert!(stream_headers(Protocol::Claude, true).is_empty());
    }

    #[test]
    fn test_scrub_collapses_duplicate_content_type_and_default_accept() {
        let client = Client::new();
        let mut built = client
            .post("http://example.com/v1/messages")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/json; charset=utf-8",
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::USER_AGENT, "claude-cli/test")
            .body("{}")
            .build()
            .unwrap();
        assert_eq!(
            built
                .headers()
                .get_all(reqwest::header::CONTENT_TYPE)
                .iter()
                .count(),
            2
        );
        assert!(!built.headers().contains_key(reqwest::header::ACCEPT));
        scrub_outbound_request_headers(&mut built);
        let cts: Vec<_> = built
            .headers()
            .get_all(reqwest::header::CONTENT_TYPE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(cts, vec!["application/json"]);
        assert_eq!(
            built
                .headers()
                .get(reqwest::header::ACCEPT)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
    }

    #[test]
    fn test_scrub_preserves_intentional_accept() {
        let client = Client::new();
        let mut built = client
            .post("http://example.com/chat/completions")
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body("{}")
            .build()
            .unwrap();
        scrub_outbound_request_headers(&mut built);
        assert_eq!(
            built
                .headers()
                .get(reqwest::header::ACCEPT)
                .and_then(|v| v.to_str().ok()),
            Some("text/event-stream")
        );
    }

    #[test]
    fn test_scrub_replaces_star_accept() {
        let client = Client::new();
        let mut built = client
            .post("http://example.com/v1/messages")
            .header(reqwest::header::ACCEPT, "*/*")
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body("{}")
            .build()
            .unwrap();
        scrub_outbound_request_headers(&mut built);
        assert_eq!(
            built
                .headers()
                .get(reqwest::header::ACCEPT)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
    }

    #[test]
    fn test_scrub_wreq_collapses_duplicate_content_type_and_default_accept() {
        let client = wreq::Client::new();
        let mut built = client
            .post("http://example.com/v1/messages")
            .header(
                wreq::header::CONTENT_TYPE,
                "application/json; charset=utf-8",
            )
            .header(wreq::header::CONTENT_TYPE, "application/json")
            .header(wreq::header::USER_AGENT, "claude-cli/test")
            .body("{}")
            .build()
            .unwrap();
        assert_eq!(
            built
                .headers()
                .get_all(wreq::header::CONTENT_TYPE)
                .iter()
                .count(),
            2
        );
        scrub_outbound_request_headers_wreq(&mut built);
        let cts: Vec<_> = built
            .headers()
            .get_all(wreq::header::CONTENT_TYPE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(cts, vec!["application/json"]);
        assert_eq!(
            built
                .headers()
                .get(wreq::header::ACCEPT)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
    }

    #[test]
    fn test_scrub_wreq_preserves_intentional_accept() {
        let client = wreq::Client::new();
        let mut built = client
            .post("http://example.com/v1/messages")
            .header(wreq::header::ACCEPT, "text/event-stream")
            .header(wreq::header::CONTENT_TYPE, "application/json")
            .body("{}")
            .build()
            .unwrap();
        scrub_outbound_request_headers_wreq(&mut built);
        assert_eq!(
            built
                .headers()
                .get(wreq::header::ACCEPT)
                .and_then(|v| v.to_str().ok()),
            Some("text/event-stream")
        );
    }

    #[test]
    fn test_scrub_wreq_replaces_star_accept() {
        let client = wreq::Client::new();
        let mut built = client
            .post("http://example.com/v1/messages")
            .header(wreq::header::ACCEPT, "*/*")
            .header(wreq::header::CONTENT_TYPE, "application/json")
            .body("{}")
            .build()
            .unwrap();
        scrub_outbound_request_headers_wreq(&mut built);
        assert_eq!(
            built
                .headers()
                .get(wreq::header::ACCEPT)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
    }

    #[tokio::test]
    async fn outbound_headers_single_content_type_and_json_accept() {
        use crate::test_support::spawn_captured_server;
        // 模拟旧 bug:extra_headers 带 Content-Type,与 upstream 再 append 叠双头
        for (protocol, path, model, stream, expect_accept) in [
            (
                Protocol::Claude,
                "/v1/messages",
                "claude-opus-5",
                false,
                "application/json",
            ),
            (
                Protocol::OpenAiChat,
                "/chat/completions",
                "gpt-4",
                false,
                "application/json",
            ),
            (
                Protocol::OpenAiChat,
                "/chat/completions",
                "gpt-4",
                true,
                "text/event-stream",
            ),
            (
                Protocol::Gemini,
                "/v1beta/models/gemini-2.5-pro:generateContent",
                "gemini-2.5-pro",
                false,
                "application/json",
            ),
        ] {
            let (server, captured) =
                spawn_captured_server(path, axum::http::StatusCode::OK, "{}").await;
            let mut extra = axum::http::HeaderMap::new();
            extra.insert(
                axum::http::header::CONTENT_TYPE,
                "application/json; charset=utf-8".parse().unwrap(),
            );
            let body = serde_json::json!({"model": model});
            let uas = mock_user_agents();
            let mut req =
                UpstreamRequest::for_test(&server.url, "sk-test", protocol, &body, &extra, &uas);
            req.provider_proxy = Some("direct");
            req.is_stream = stream;
            let result = UpstreamClient::new(Some("direct".into()))
                .request(req)
                .await
                .unwrap();
            assert_eq!(result.status, axum::http::StatusCode::OK, "{protocol:?}");
            assert_eq!(
                captured.header_values("content-type"),
                vec!["application/json"],
                "{protocol:?} content-type"
            );
            assert_eq!(
                captured.header_values("accept"),
                vec![expect_accept],
                "{protocol:?} accept"
            );
        }
    }

    #[test]
    fn test_url_join_no_double_version() {
        // openai 协议:base_url 已含版本前缀,路径不再重复 /v1
        let base = "https://dashscope.aliyuncs.com/compatible-mode/v1";
        let url = format!(
            "{}{}",
            base.trim_end_matches('/'),
            endpoint_path(Protocol::OpenAiChat, false)
        );
        assert_eq!(
            url,
            "https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions"
        );

        // 自定义版本前缀(如 /v3):同样不重复
        let base = "https://ark.cn-beijing.volces.com/api/v3";
        let url = format!(
            "{}{}",
            base.trim_end_matches('/'),
            endpoint_path(Protocol::OpenAiChat, false)
        );
        assert_eq!(
            url,
            "https://ark.cn-beijing.volces.com/api/v3/chat/completions"
        );

        // claude 协议:base_url 不含版本,路径带 /v1
        let base = "https://example.com/claude-proxy";
        let url = format!(
            "{}{}",
            base.trim_end_matches('/'),
            endpoint_path(Protocol::Claude, false)
        );
        assert_eq!(url, "https://example.com/claude-proxy/v1/messages");
    }

    #[test]
    fn test_proxy_priority() {
        // provider 覆盖 > 全局;都缺省、空值或非法为错误(不再静默直连)
        let cases = [
            (
                Some("http://global-proxy:8080"),
                Some("http://provider-proxy:9090"),
                Some("http://provider-proxy:9090"),
            ),
            (
                Some("http://global-proxy:8080"),
                Some("direct"),
                Some("direct"),
            ),
            // 回归:none/DIRECT 曾被 reqwest 补成 http://none:80
            (
                Some("http://global-proxy:8080"),
                Some(" NONE "),
                Some("direct"),
            ),
            (Some("http://global-proxy:8080"), Some(""), None),
            (
                Some("http://global-proxy:8080"),
                None,
                Some("http://global-proxy:8080"),
            ),
            (Some("socks5://g:1080"), None, Some("socks5h://g:1080")),
            (None, Some("127.0.0.1:7897"), None),
            (None, None, None),
        ];
        for (global, provider, expected) in cases {
            let client = UpstreamClient::new(global.map(Into::into));
            assert_eq!(
                client.resolve_proxy(provider).ok().as_deref(),
                expected,
                "global={global:?}, provider={provider:?}"
            );
        }
    }

    #[test]
    fn socks5h_proxy_key_builds_both_lanes() {
        // socks5 被规范为 socks5h:reqwest 与 wreq 车道都须能用该键建 client
        let client = UpstreamClient::new(Some("socks5://127.0.0.1:1080".into()));
        let key = client.resolve_proxy(None).unwrap();
        assert_eq!(key, "socks5h://127.0.0.1:1080");
        client.client_for(&key, false).unwrap();
        client.fp_client_for(&key, false).unwrap();
    }

    #[test]
    fn drop_pooled_client_removes_cached_reqwest_and_fp() {
        let client = UpstreamClient::new(Some("direct".into()));
        client.client_for("direct", false).unwrap();
        assert_eq!(client.clients.lock().unwrap().len(), 1);
        client.drop_pooled_client(None, Protocol::OpenAiChat, &axum::http::HeaderMap::new());
        assert!(client.clients.lock().unwrap().is_empty());

        client.fp_client_for("direct", false).unwrap();
        assert_eq!(client.fp_clients.lock().unwrap().len(), 1);
        client.drop_pooled_client(None, Protocol::Claude, &axum::http::HeaderMap::new());
        assert!(
            client.fp_clients.lock().unwrap().is_empty(),
            "Claude fingerprint lane must drop fp_clients"
        );
    }

    #[test]
    fn test_stale_connection_detects_reset_not_timeout_message() {
        assert!(is_stale_connection(&anyhow::anyhow!(
            "connection reset by peer"
        )));
        assert!(is_stale_connection(&anyhow::anyhow!("Broken pipe")));
        assert!(
            !is_stale_connection(&anyhow::anyhow!("上游请求超时 (60s)")),
            "send/等响应头超时不得进入死连接重试"
        );
        assert!(
            !is_stale_connection(
                &anyhow::anyhow!("error sending request").context("上游请求超时 (60s)")
            ),
            "错误链上的 SEND_TIMEOUT 文案也不得判 stale"
        );
        assert!(!is_stale_connection(&anyhow::anyhow!("invalid api key")));
        assert!(
            !is_stale_connection(&anyhow::anyhow!("request canceled")),
            "用户取消不得进入死连接重试"
        );
    }

    // ── B4:死连接重试分类 ─────────────────────────────────────────────

    #[test]
    fn test_stale_classification_flags_beat_string_match() {
        // 建连失败/建连超时标志优先:即使消息含 reset 字样也不算 stale
        assert!(!stale_by_classification(
            true,
            false,
            &anyhow::anyhow!("connection reset by peer")
        ));
        assert!(!stale_by_classification(
            false,
            true,
            &anyhow::anyhow!("connection reset by peer")
        ));
        // 无标志时按消息判 stale
        assert!(stale_by_classification(
            false,
            false,
            &anyhow::anyhow!("connection reset by peer")
        ));
        // 错误链深层消息也要能匹配(reqwest Display 不含 source)
        let chained = anyhow::anyhow!("connection closed before message completed")
            .context("error sending request");
        assert!(stale_by_classification(false, false, &chained));
    }

    fn mock_user_agents() -> crate::http::UserAgentSet {
        crate::http::UserAgentSet {
            claude_cli: std::sync::Arc::new("claude-cli/2.1.258".into()),
            codex_tui: std::sync::Arc::new("codex_cli_rs/0.153.3".into()),
            grok_version: std::sync::Arc::new("1.0.5".into()),
        }
    }

    async fn send_test_request(
        client: &UpstreamClient,
        addr: std::net::SocketAddr,
        user_agents: &crate::http::UserAgentSet,
    ) -> anyhow::Result<crate::upstream::UpstreamResponse> {
        let url = format!("http://{addr}");
        let body = serde_json::json!({"model": "gpt-4", "messages": []});
        let extra = axum::http::HeaderMap::new();
        client
            .request(UpstreamRequest::for_test(
                &url,
                "sk-test",
                Protocol::OpenAiChat,
                &body,
                &extra,
                user_agents,
            ))
            .await
    }

    #[tokio::test]
    async fn connect_and_timeout_do_not_retry() {
        for timeout in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            // 保留监听端口但不返回响应,产生真实 reqwest timeout。
            let _listener = if timeout {
                Some(listener)
            } else {
                drop(listener);
                None
            };
            let client = UpstreamClient::new(Some("direct".into()));
            client.clients.lock().unwrap().insert(
                ("direct".into(), false),
                Client::builder()
                    .no_proxy()
                    .timeout(std::time::Duration::from_millis(100))
                    .build()
                    .unwrap(),
            );
            let err = send_test_request(&client, addr, &mock_user_agents())
                .await
                .unwrap_err();
            let transport = err.downcast_ref::<reqwest::Error>().unwrap();
            assert_eq!(transport.is_timeout(), timeout);
            if !timeout {
                assert!(transport.is_connect());
            }
            assert!(!is_stale_connection(&err));
            assert_eq!(*client.attempts.lock().unwrap(), [format!("http://{addr}")]);
        }
    }

    #[tokio::test]
    async fn stale_connection_retries_at_most_once() {
        use tokio::io::AsyncReadExt;
        for recover in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                for _ in 0..if recover { 1 } else { 2 } {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let _ = socket.read(&mut [0; 4096]).await.unwrap();
                }
                if recover {
                    axum::serve(listener, axum::Router::new().fallback(|| async { "ok" }))
                        .await
                        .unwrap();
                }
            });
            let client = UpstreamClient::new(Some("direct".into()));
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                send_test_request(&client, addr, &mock_user_agents()),
            )
            .await;
            server.abort();
            let result = result.expect("重试必须有界完成");
            assert_eq!(result.is_ok(), recover);
            assert_eq!(
                *client.attempts.lock().unwrap(),
                vec![format!("http://{addr}"); 2]
            );
        }
    }

    /// count_tokens 同款指纹出口:stale 丢池后至多重试一次
    #[tokio::test]
    async fn fp_stale_connection_retries_at_most_once() {
        use tokio::io::AsyncReadExt;
        for recover in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                for _ in 0..if recover { 1 } else { 2 } {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let _ = socket.read(&mut [0; 4096]).await.unwrap();
                }
                if recover {
                    axum::serve(listener, axum::Router::new().fallback(|| async { "ok" }))
                        .await
                        .unwrap();
                }
            });
            let client = UpstreamClient::new(Some("direct".into()));
            let url = format!("http://{addr}/v1/messages/count_tokens");
            let body = serde_json::json!({"model": "claude-sonnet-4-5", "messages": []});
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.send_fp_json_with_stale_retry(
                    None,
                    &url,
                    "claude-cli/test",
                    "sk-test",
                    &axum::http::HeaderMap::new(),
                    &body,
                ),
            )
            .await;
            server.abort();
            let result = result.expect("指纹车道重试必须有界完成");
            assert_eq!(result.is_ok(), recover);
            assert_eq!(*client.attempts.lock().unwrap(), vec![url; 2]);
        }
    }

    /// 307 上游 + Codex 订阅身份头:禁跟随,身份头不外泄到重定向目标
    #[tokio::test]
    async fn codex_identity_header_disables_redirect() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_hit = std::sync::Arc::new(AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&target_hit);
        let target_server = tokio::spawn(async move {
            let app = axum::Router::new().fallback(move || {
                let flag = std::sync::Arc::clone(&flag);
                async move {
                    flag.store(true, Ordering::SeqCst);
                    "ok"
                }
            });
            axum::serve(target_listener, app).await.unwrap();
        });

        let source_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source_addr = source_listener.local_addr().unwrap();
        let location = format!("http://{target_addr}/responses");
        let source_server = tokio::spawn(async move {
            let app = axum::Router::new().fallback(move || {
                let location = location.clone();
                async move { axum::response::Redirect::temporary(&location) }
            });
            axum::serve(source_listener, app).await.unwrap();
        });

        let client = UpstreamClient::new(Some("direct".into()));
        let mut extra = axum::http::HeaderMap::new();
        extra.insert(
            axum::http::HeaderName::from_static("chatgpt-account-id"),
            "acct-123".parse().unwrap(),
        );
        let url = format!("http://{source_addr}");
        let body = serde_json::json!({"model": "gpt-5.6-terra", "input": []});
        let uas = mock_user_agents();
        let resp = client
            .request(UpstreamRequest::for_test(
                &url,
                "codex-access-token",
                Protocol::OpenAiResponses,
                &body,
                &extra,
                &uas,
            ))
            .await
            .unwrap();

        // 307 原样返回,不跟随,重定向目标无请求
        assert_eq!(resp.status.as_u16(), 307);
        assert!(!target_hit.load(Ordering::SeqCst), "重定向目标不应收到请求");

        source_server.abort();
        target_server.abort();
    }

    /// 无 Codex 身份头:redirect 行为不变(默认跟随)
    #[tokio::test]
    async fn non_codex_request_follows_redirect() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_hit = std::sync::Arc::new(AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&target_hit);
        let target_server = tokio::spawn(async move {
            let app = axum::Router::new().fallback(move || {
                let flag = std::sync::Arc::clone(&flag);
                async move {
                    flag.store(true, Ordering::SeqCst);
                    "ok"
                }
            });
            axum::serve(target_listener, app).await.unwrap();
        });

        let source_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source_addr = source_listener.local_addr().unwrap();
        let location = format!("http://{target_addr}/responses");
        let source_server = tokio::spawn(async move {
            let app = axum::Router::new().fallback(move || {
                let location = location.clone();
                async move { axum::response::Redirect::temporary(&location) }
            });
            axum::serve(source_listener, app).await.unwrap();
        });

        let client = UpstreamClient::new(Some("direct".into()));
        let url = format!("http://{source_addr}");
        let body = serde_json::json!({"model": "gpt-5.6-terra", "input": []});
        let extra = axum::http::HeaderMap::new();
        let uas = mock_user_agents();
        let resp = client
            .request(UpstreamRequest::for_test(
                &url,
                "sk-test",
                Protocol::OpenAiResponses,
                &body,
                &extra,
                &uas,
            ))
            .await
            .unwrap();

        assert_eq!(resp.status.as_u16(), 200);
        assert!(target_hit.load(Ordering::SeqCst), "默认应跟随 redirect");

        source_server.abort();
        target_server.abort();
    }

    #[test]
    fn test_client_caching() {
        let client = UpstreamClient::new(Some("direct".into()));
        let _c1 = client.client_for("direct", false).unwrap();
        let _c2 = client.client_for("direct", false).unwrap();
        // 同一 proxy_key 应返回相同 client(Arc clone)
        // 通过计数验证缓存命中
        let count_before = client.clients.lock().unwrap().len();
        let _c3 = client.client_for("direct", false).unwrap();
        let count_after = client.clients.lock().unwrap().len();
        assert_eq!(count_before, count_after, "缓存应命中,不应重建 client");
    }

    #[test]
    fn test_client_different_proxies() {
        let client = UpstreamClient::new(Some("direct".into()));
        let _c1 = client.client_for("direct", false).unwrap();
        let _c2 = client.client_for("http://proxy1:8080", false).unwrap();
        let _c3 = client.client_for("http://proxy2:9090", false).unwrap();
        assert_eq!(client.clients.lock().unwrap().len(), 3);
    }

    #[test]
    fn test_claude_fp_lane_isolates_client_pool() {
        let client = UpstreamClient::new(Some("direct".into()));
        let _default = client.client_for("direct", false).unwrap();
        let _fp = client.fp_client_for("direct", false).unwrap();
        assert_eq!(client.clients.lock().unwrap().len(), 1);
        assert_eq!(client.fp_clients.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn responses_routing_fields_precede_large_input_on_the_wire() {
        use crate::test_support::{CapturedUpstream, TestServer};
        for (tier, subscription) in [
            (None, false),
            (Some("priority"), false),
            (Some("priority"), true),
        ] {
            let captured = CapturedUpstream::default();
            let cap = captured.clone();
            let server = TestServer::spawn(
                axum::Router::new()
                    .route(
                        "/responses",
                        axum::routing::post(
                            move |headers: axum::http::HeaderMap, body: bytes::Bytes| {
                                let cap = cap.clone();
                                async move {
                                    cap.record(headers, body);
                                    "{}"
                                }
                            },
                        ),
                    )
                    .layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024)),
            )
            .await;
            let mut body = serde_json::json!({
                "instructions": "Say hi",
                "input": [{"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "x".repeat(2 * 1024 * 1024)}
                ]}],
                "tools": [{"z": 1, "a": 2}],
                "model": "gpt-test",
                "stream": true
            });
            if let Some(tier) = tier {
                body["service_tier"] = tier.into();
            }
            let original = serde_json::to_vec(&body).unwrap();
            let mut extra = axum::http::HeaderMap::new();
            if subscription {
                extra.insert("chatgpt-account-id", "acct-123".parse().unwrap());
            }
            let uas = mock_user_agents();
            let mut req = UpstreamRequest::for_test(
                &server.url,
                "sk-test",
                Protocol::OpenAiResponses,
                &body,
                &extra,
                &uas,
            );
            req.provider_proxy = Some("direct");
            req.is_stream = true;
            let response = UpstreamClient::new(Some("direct".into()))
                .request(req)
                .await
                .unwrap();
            assert_eq!(response.status, axum::http::StatusCode::OK);
            assert_eq!(
                captured.header("content-encoding").as_deref(),
                subscription.then_some("zstd")
            );
            let raw = captured.raw_body.lock().unwrap().clone().unwrap();
            let decoded = if subscription {
                zstd::stream::decode_all(&raw[..]).unwrap()
            } else {
                raw.to_vec()
            };
            let wire = std::str::from_utf8(&decoded).unwrap();
            let prefix = if tier.is_some() {
                r#"{"model":"gpt-test","stream":true,"service_tier":"priority","instructions":"Say hi","input":"#
            } else {
                r#"{"model":"gpt-test","stream":true,"instructions":"Say hi","input":"#
            };
            assert!(
                wire.starts_with(prefix),
                "路由字段必须在 input 前，subscription={subscription}, tier={tier:?}"
            );
            assert!(wire.ends_with(r#""tools":[{"z":1,"a":2}]}"#));
            assert!(decoded.len() > 2 * 1024 * 1024);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&decoded).unwrap(),
                body
            );
            assert_eq!(serde_json::to_vec(&body).unwrap(), original);
        }
    }

    #[test]
    fn request_serialization_preserves_other_protocols_and_missing_fields() {
        let body = serde_json::json!({
            "input": [{"z": 1, "a": 2}], "service_tier": null, "stream": false, "model": "test"
        });
        let original = serde_json::to_vec(&body).unwrap();
        for protocol in [Protocol::Claude, Protocol::OpenAiChat, Protocol::Gemini] {
            assert_eq!(serialize_request_body(protocol, &body).unwrap(), original);
        }
        assert_eq!(
            std::str::from_utf8(&serialize_request_body(Protocol::OpenAiResponses, &body).unwrap())
                .unwrap(),
            r#"{"model":"test","stream":false,"service_tier":null,"input":[{"z":1,"a":2}]}"#
        );
        for body in [
            serde_json::json!({"input": []}),
            serde_json::json!({}),
            serde_json::json!(null),
        ] {
            assert_eq!(
                serialize_request_body(Protocol::OpenAiResponses, &body).unwrap(),
                serde_json::to_vec(&body).unwrap()
            );
        }
    }

    #[test]
    fn test_codex_routing_hint_includes_service_tier() {
        // 对齐 CPA applyCodexRoutingHint:任意非空 service_tier 原样追加
        assert_eq!(
            codex_routing_hint("gpt-5", &serde_json::json!({"service_tier": "priority"})),
            Some("model=gpt-5;tier=priority".to_string())
        );
        assert_eq!(
            codex_routing_hint("gpt-5", &serde_json::json!({"service_tier": "ultrafast"})),
            Some("model=gpt-5;tier=ultrafast".to_string())
        );
        assert_eq!(
            codex_routing_hint("gpt-5", &serde_json::json!({"service_tier": "  "})),
            Some("model=gpt-5".to_string())
        );
        assert_eq!(
            codex_routing_hint("gpt-5", &serde_json::json!({})),
            Some("model=gpt-5".to_string())
        );
    }

    #[test]
    fn test_codex_routing_hint_rejects_non_gpt_model() {
        assert_eq!(codex_routing_hint("grok-4", &serde_json::json!({})), None);
    }
}
