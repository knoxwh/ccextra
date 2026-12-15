// 上游请求客户端:一条请求构建路径,按 TLS 档位选后端(backend/default.rs reqwest + rustls,
// backend/bun.rs wreq + BoringSSL 复刻 Claude Code),连接池按 (档位, 代理, 是否禁 redirect) 缓存。
//
// 支持代理:全局 proxy 兜底 + 每 provider 覆盖。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use axum::http::HeaderValue;
use axum::http::header::{
    ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_TYPE, USER_AGENT,
};
use ccextra_core::route::{Protocol, TlsProfile};

mod backend;
mod policy;
mod transport;

pub(crate) use backend::build_control_plane_client;
pub use backend::{build_bun_client, build_default_client};
pub(crate) use policy::select_tls_profile;
pub(crate) use transport::{ExecuteError, HttpClient, OutboundRequest};
pub use transport::{UpstreamBody, UpstreamResponse};
use transport::{is_stale_connection, send};

/// 连接池空闲淘汰(短于常见 NAT/LB 静默掐线窗口;流 chunk idle 180s 不是池寿命)。
pub(crate) const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
/// TCP keepalive 首探间隔:半开连接更快被内核发现(Bun 档位仅 HTTP/1.1、无 h2 ping 时尤其有用)。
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

/// 每个请求都要用到的流式头集合,避免在 request 里内联判断
/// (chat / responses 流式声明 SSE;claude 直通不掺头)
///
/// 流式请求显式声明 SSE 并禁止中间缓存复用响应。
fn stream_headers(protocol: Protocol, is_stream: bool) -> Vec<(&'static str, &'static str)> {
    if !is_stream || !matches!(protocol, Protocol::OpenAiChat | Protocol::OpenAiResponses) {
        return Vec::new();
    }
    vec![
        (ACCEPT.as_str(), "text/event-stream"),
        (CACHE_CONTROL.as_str(), "no-cache"),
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

/// 连接池键:同一 (TLS 档位, 最终代理, 是否禁 redirect) 共用一个 client。
///
/// `no_redirect`:Codex 订阅请求(带 chatgpt-account-id 头)与官方透传禁跟随 redirect。
/// 跨 host redirect 只剥 Authorization/Cookie 类敏感头,自定义身份头
/// (chatgpt-account-id / Session-Id / Originator)会原样转发到重定向目标,
/// 泄漏订阅身份。对齐 codex CLI:带账号路由头的请求 redirect Policy::none()。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PoolKey {
    pub profile: TlsProfile,
    pub proxy: String,
    pub no_redirect: bool,
}

/// 请求头构建收尾:非法头名/头值在这里统一报「构建上游请求失败」。
fn finish_headers(builder: axum::http::request::Builder) -> anyhow::Result<axum::http::HeaderMap> {
    builder
        .body(())
        .map(|req| req.into_parts().0.headers)
        .map_err(|e| anyhow::anyhow!("构建上游请求失败: {e}"))
}

/// `Authorization: Bearer <token>`,标记敏感(不进 Debug 日志,h2 HPACK 不索引)。
fn bearer_value(token: &str) -> anyhow::Result<HeaderValue> {
    let mut value = HeaderValue::try_from(format!("Bearer {token}"))
        .map_err(|e| anyhow::anyhow!("构建上游请求失败: {e}"))?;
    value.set_sensitive(true);
    Ok(value)
}

/// 发起上游请求的参数包:避免按位置传十余个同类型 Option<&str> 错位
pub(crate) struct UpstreamRequest<'a> {
    pub base_url: &'a str,
    pub api_key: &'a str,
    pub protocol: Protocol,
    /// provider 显式 `tls_profile`;None 时按 [`policy::select_tls_profile`] 推断
    pub tls_profile: Option<TlsProfile>,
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
            tls_profile: None,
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

#[derive(Clone)]
pub struct UpstreamClient {
    global_proxy: Option<String>,
    /// 全部出站 client(通用路径、count_tokens、官方透传),按 [`PoolKey`] 缓存
    clients: std::sync::Arc<Mutex<HashMap<PoolKey, HttpClient>>>,
    #[cfg(test)]
    pub(crate) attempts: std::sync::Arc<Mutex<Vec<String>>>,
}

impl UpstreamClient {
    pub fn new(global_proxy: Option<String>) -> Self {
        Self {
            global_proxy,
            clients: std::sync::Arc::new(Mutex::new(HashMap::new())),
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

    /// 按池键取(或构建)client。
    pub(crate) fn client(&self, key: &PoolKey) -> anyhow::Result<HttpClient> {
        let mut clients = self
            .clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(c) = clients.get(key) {
            return Ok(c.clone());
        }
        let client = backend::build(key)?;
        clients.insert(key.clone(), client.clone());
        Ok(client)
    }

    /// stale 重试前丢掉缓存 Client,迫使重建空池,避免毒化连接再被借出。
    fn drop_pooled_client(&self, key: &PoolKey) {
        self.clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(key);
    }

    /// 当前已缓存的池键(测试断言池隔离 / 丢池)
    #[cfg(test)]
    pub(crate) fn pooled_keys(&self) -> Vec<PoolKey> {
        self.clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    /// 通用请求的池键:档位见 [`policy::select_tls_profile`],Codex 订阅(chatgpt-account-id)禁 redirect。
    fn pool_key(&self, req: &UpstreamRequest<'_>) -> anyhow::Result<PoolKey> {
        Ok(PoolKey {
            profile: policy::select_tls_profile(req.protocol, req.tls_profile, req.base_url),
            proxy: self.resolve_proxy(req.provider_proxy)?,
            no_redirect: req.extra_headers.contains_key("chatgpt-account-id"),
        })
    }

    /// 向 `provider` POST JSON(count_tokens 等不走 `request_encoded` 的出口):Bearer 取
    /// provider key,同款出站头 scrub、`SEND_TIMEOUT` 等响应头上限,stale 时丢缓存 Client
    /// 至多重试一次。
    pub(crate) async fn send_json_with_stale_retry(
        &self,
        provider: &ccextra_core::route::ProviderConfig,
        url: &str,
        user_agent: &str,
        extra_headers: &axum::http::HeaderMap,
        body: &serde_json::Value,
    ) -> anyhow::Result<UpstreamResponse> {
        let key = PoolKey {
            profile: policy::select_tls_profile(provider.protocol, provider.tls_profile, url),
            proxy: self.resolve_proxy(provider.proxy_url.as_deref())?,
            no_redirect: false,
        };
        let mut headers = axum::http::Request::builder()
            .header(USER_AGENT, user_agent)
            .header(AUTHORIZATION, bearer_value(&provider.key)?);
        for (name, value) in extra_headers {
            headers = headers.header(name, value);
        }
        let headers = finish_headers(headers.header(CONTENT_TYPE, "application/json"))?;
        let body = bytes::Bytes::from(
            serde_json::to_vec(body).map_err(|e| anyhow::anyhow!("构建上游请求失败: {e}"))?,
        );
        let mut stale_retried = false;
        loop {
            #[cfg(test)]
            self.attempts.lock().unwrap().push(url.to_owned());
            let client = self.client(&key)?;
            let outbound = OutboundRequest {
                url: url.to_owned(),
                headers: headers.clone(),
                body: body.clone(),
            };
            match send(&client, outbound, SEND_TIMEOUT).await {
                Ok(resp) => return Ok(resp.into()),
                Err(e) if !stale_retried && is_stale_connection(&e) => {
                    tracing::warn!(error = %e, "上游连接失效,丢缓存 Client 后重试一次");
                    self.drop_pooled_client(&key);
                    stale_retried = true;
                }
                Err(e) => return Err(e),
            }
        }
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
                // 代理无效时请求本身已失败,无缓存 Client 可丢
                if let Ok(key) = self.pool_key(&req) {
                    self.drop_pooled_client(&key);
                }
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
            tls_profile: _,
            provider_proxy: _,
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
        let key = self.pool_key(params)?;
        let client = self.client(&key)?;
        // chatgpt-account-id 仅 Codex OAuth 订阅请求携带:禁 redirect(见 pool_key)+ zstd 压缩标记
        let codex_subscription = key.no_redirect;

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
        let mut req = axum::http::Request::builder().header(USER_AGENT, &ua);
        if matches!(protocol, Protocol::Gemini) {
            req = req.header("x-goog-api-key", api_key);
        } else {
            req = req.header(AUTHORIZATION, bearer_value(api_key)?);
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
            if url.parse::<axum::http::Uri>().is_ok_and(|parsed| {
                parsed
                    .host()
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
                "grok 头注入"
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
            req = req.header(CONTENT_ENCODING, "zstd");
        }
        let headers = finish_headers(req.header(CONTENT_TYPE, "application/json"))?;
        let outbound = OutboundRequest {
            url,
            headers,
            body: bytes::Bytes::clone(body_bytes),
        };
        Ok(send(&client, outbound, header_wait(is_stream))
            .await?
            .into())
    }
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
            (
                "cli-chat-proxy.grok.com",
                Protocol::Claude,
                "grok-4.7",
                None,
            ),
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
                pool_key(TlsProfile::Default, "direct", false),
                HttpClient::Default(
                    reqwest::Client::builder()
                        .no_proxy()
                        .resolve(&host.to_ascii_lowercase(), addr)
                        .build()
                        .unwrap(),
                ),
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
                (ACCEPT.as_str(), "text/event-stream"),
                (CACHE_CONTROL.as_str(), "no-cache"),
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

    #[tokio::test]
    async fn outbound_headers_single_content_type_and_json_accept() {
        use crate::test_support::spawn_captured_server;
        // 模拟旧 bug:extra_headers 带 Content-Type,与 upstream 再 append 叠双头;
        // 覆盖 Default(reqwest) 与 Bun(wreq) 两个后端的真实出站头
        for (protocol, tls_profile, expected_profile, path, model, stream, expect_accept) in [
            (
                Protocol::Claude,
                None,
                TlsProfile::Default,
                "/v1/messages",
                "claude-opus-5",
                false,
                "application/json",
            ),
            (
                Protocol::Claude,
                Some(TlsProfile::Bun),
                TlsProfile::Bun,
                "/v1/messages",
                "claude-opus-5",
                false,
                "application/json",
            ),
            (
                Protocol::OpenAiChat,
                None,
                TlsProfile::Default,
                "/chat/completions",
                "gpt-4",
                false,
                "application/json",
            ),
            (
                Protocol::OpenAiChat,
                None,
                TlsProfile::Default,
                "/chat/completions",
                "gpt-4",
                true,
                "text/event-stream",
            ),
            (
                Protocol::Gemini,
                None,
                TlsProfile::Default,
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
            req.tls_profile = tls_profile;
            req.provider_proxy = Some("direct");
            req.is_stream = stream;
            let client = UpstreamClient::new(Some("direct".into()));
            let result = client.request(req).await.unwrap();
            assert_eq!(
                result.status,
                axum::http::StatusCode::OK,
                "{protocol:?} {tls_profile:?}"
            );
            assert_eq!(
                client.pooled_keys(),
                vec![pool_key(expected_profile, "direct", false)],
                "{protocol:?} {tls_profile:?} pool"
            );
            assert_eq!(
                captured.header_values("content-type"),
                vec!["application/json"],
                "{protocol:?} {tls_profile:?} content-type"
            );
            assert_eq!(
                captured.header_values("accept"),
                vec![expect_accept],
                "{protocol:?} {tls_profile:?} accept"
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

    fn pool_key(profile: TlsProfile, proxy: &str, no_redirect: bool) -> PoolKey {
        PoolKey {
            profile,
            proxy: proxy.into(),
            no_redirect,
        }
    }

    #[test]
    fn socks5h_proxy_key_builds_both_lanes() {
        // socks5 被规范为 socks5h:两个后端都须能用该键建 client
        let client = UpstreamClient::new(Some("socks5://127.0.0.1:1080".into()));
        let key = client.resolve_proxy(None).unwrap();
        assert_eq!(key, "socks5h://127.0.0.1:1080");
        for profile in [TlsProfile::Default, TlsProfile::Bun] {
            for no_redirect in [false, true] {
                client
                    .client(&pool_key(profile, &key, no_redirect))
                    .unwrap();
            }
        }
        assert_eq!(client.pooled_keys().len(), 4);
    }

    #[test]
    fn drop_pooled_client_removes_only_that_key() {
        let client = UpstreamClient::new(Some("direct".into()));
        let default = pool_key(TlsProfile::Default, "direct", false);
        let bun = pool_key(TlsProfile::Bun, "direct", false);
        client.client(&default).unwrap();
        client.client(&bun).unwrap();
        client.drop_pooled_client(&default);
        assert_eq!(client.pooled_keys(), vec![bun.clone()]);
        client.drop_pooled_client(&bun);
        assert!(client.pooled_keys().is_empty());
    }

    #[test]
    fn request_pool_key_follows_tls_policy_and_codex_identity() {
        const RELAY: &str = "https://relay.example/claude";
        const OFFICIAL: &str = "https://api.anthropic.com";
        let client = UpstreamClient::new(Some("direct".into()));
        let body = serde_json::json!({});
        let uas = mock_user_agents();
        let plain = axum::http::HeaderMap::new();
        let mut codex = axum::http::HeaderMap::new();
        codex.insert("chatgpt-account-id", "acct".parse().unwrap());
        let key = |base_url, protocol, tls_profile, extra| {
            let mut req = UpstreamRequest::for_test(base_url, "k", protocol, &body, extra, &uas);
            req.tls_profile = tls_profile;
            client.pool_key(&req).unwrap()
        };
        let cases = [
            (
                RELAY,
                Protocol::Claude,
                None,
                &plain,
                TlsProfile::Default,
                false,
            ),
            (
                OFFICIAL,
                Protocol::Claude,
                None,
                &plain,
                TlsProfile::Bun,
                false,
            ),
            (
                RELAY,
                Protocol::Claude,
                Some(TlsProfile::Bun),
                &plain,
                TlsProfile::Bun,
                false,
            ),
            (
                OFFICIAL,
                Protocol::Claude,
                Some(TlsProfile::Default),
                &plain,
                TlsProfile::Default,
                false,
            ),
            (
                RELAY,
                Protocol::OpenAiChat,
                None,
                &plain,
                TlsProfile::Default,
                false,
            ),
            (
                RELAY,
                Protocol::OpenAiResponses,
                None,
                &codex,
                TlsProfile::Default,
                true,
            ),
            (
                RELAY,
                Protocol::OpenAiResponses,
                Some(TlsProfile::Bun),
                &codex,
                TlsProfile::Bun,
                true,
            ),
        ];
        for (base_url, protocol, tls_profile, extra, profile, no_redirect) in cases {
            assert_eq!(
                key(base_url, protocol, tls_profile, extra),
                pool_key(profile, "direct", no_redirect),
                "{base_url} {protocol:?} {tls_profile:?}"
            );
        }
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
                pool_key(TlsProfile::Default, "direct", false),
                HttpClient::Default(
                    reqwest::Client::builder()
                        .no_proxy()
                        .timeout(std::time::Duration::from_millis(100))
                        .build()
                        .unwrap(),
                ),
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

    /// count_tokens 出口(两档位):stale 丢池后至多重试一次,池键按 provider `tls_profile`
    #[tokio::test]
    async fn send_json_stale_connection_retries_at_most_once() {
        use tokio::io::AsyncReadExt;
        for (profile, recover) in [
            (TlsProfile::Bun, false),
            (TlsProfile::Bun, true),
            (TlsProfile::Default, false),
            (TlsProfile::Default, true),
        ] {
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
            let mut provider = ccextra_core::route::ProviderConfig::new(
                "claude".into(),
                Protocol::Claude,
                vec![format!("http://{addr}")],
                "sk-test".into(),
                None,
                false,
                Vec::new(),
            );
            provider.tls_profile = Some(profile);
            let body = serde_json::json!({"model": "claude-sonnet-4-5", "messages": []});
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.send_json_with_stale_retry(
                    &provider,
                    &url,
                    "claude-cli/test",
                    &axum::http::HeaderMap::new(),
                    &body,
                ),
            )
            .await;
            server.abort();
            let result = result.expect("stale 重试必须有界完成");
            assert_eq!(result.is_ok(), recover, "{profile:?}");
            assert_eq!(*client.attempts.lock().unwrap(), vec![url; 2]);
            assert_eq!(
                client.pooled_keys(),
                vec![pool_key(profile, "direct", false)]
            );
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
        let key = pool_key(TlsProfile::Default, "direct", false);
        client.client(&key).unwrap();
        client.client(&key).unwrap();
        assert_eq!(
            client.pooled_keys(),
            vec![key],
            "缓存应命中,不应重建 client"
        );
    }

    #[test]
    fn test_pool_keyed_by_profile_proxy_and_redirect() {
        let client = UpstreamClient::new(Some("direct".into()));
        for profile in [TlsProfile::Default, TlsProfile::Bun] {
            for proxy in ["direct", "http://proxy1:8080", "socks5h://proxy2:1080"] {
                for no_redirect in [false, true] {
                    client
                        .client(&pool_key(profile, proxy, no_redirect))
                        .unwrap();
                }
            }
        }
        assert_eq!(client.pooled_keys().len(), 12);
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
