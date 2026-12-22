use axum::http::HeaderMap;
use ccextra_core::cache_stabilization::{
    DriftApiKind, DriftObserveOptions, maybe_observe_request_drift_with,
};
use ccextra_core::convert::{
    clamp_passthrough_effort, convert_passthrough, convert_to_openai_chat_with,
    convert_to_openai_responses_with, ensure_grok_reasoning_summary, is_kimi_thinking_replay_model,
    kimi_thinking_replay_model_family, sanitize_gpt_reasoning_items,
    sanitize_openai_chat_after_payload, sanitize_passthrough_prompt,
};
use ccextra_core::normalize::{
    TargetShape, normalize_anthropic_full, normalize_anthropic_pretransform, normalize_target_post,
};
use ccextra_core::prompt_cache::inject_prompt_cache_key;
use ccextra_core::route::{Protocol, resolve_route};
use ccextra_core::session::{extract_claude_code_session, extract_claude_code_thread};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

use crate::http::AppState;
use crate::http::claude_relay::{claude_inbound_user_agent, claude_passthrough_headers};
use crate::http::error::AppError;
use crate::upstream::{UpstreamResponse, is_gpt_model, is_grok_model};

use super::diagnostics::dump_upstream_request;
use super::outbound::{
    apply_payload_overrides, resolve_outbound_model, should_inject_prompt_cache_key,
};
use super::relay::ReplayTap;

/// OAuth 订阅凭证刷新目标(预刷新失败硬失败;上游 401 强制刷新后重试一次)。
/// `path` 为扫描到的凭证文件实际路径。
#[derive(Debug, Clone)]
pub(crate) enum OAuthRefreshTarget {
    Codex { path: String },
    Xai { path: String },
}

pub(crate) struct PreparedMessageRequest {
    pub route: ccextra_core::route::RouteDecision,
    pub body_json: Value,
    /// 已序列化(+可选 zstd)的出站 body;URL/401/unfit 重试复用。
    /// body_json 变更或 chatgpt-account-id 使 compress 翻转后须 reencode
    pub encoded_body: bytes::Bytes,
    pub is_stream: bool,
    /// 出站到上游是否走流式(Codex OAuth 收到入站 stream=false 时强制 true,
    /// 在 deliver_response 中聚合 SSE 终态再返回非流 JSON)
    pub upstream_is_stream: bool,
    pub upstream_base_urls: Vec<String>,
    /// 本轮实际生效的 base_url(多 URL 轮转后记录;内部重试用它,不倒退回 `[0]`)
    pub active_base_url: Option<String>,
    pub upstream_key: String,
    pub upstream_proxy: Option<String>,
    /// 可刷新的 OAuth 订阅凭证;API key provider 为 None
    pub oauth_refresh: Option<OAuthRefreshTarget>,
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub extra_headers: HeaderMap,
    pub inbound_user_agent: Option<String>,
    /// 入站 URI query(不含 `?`);Claude 直通原样接到上游 path。
    pub inbound_query: Option<String>,
    pub estimated_input_tokens: Option<usize>,
    pub tool_names: Option<Arc<HashMap<String, String>>>,
    /// 按协议互斥的响应侧 replay 作用域(Responses / Kimi)
    pub replay: ReplayScope,
    /// 客户端入站 model 别名(body.model 路由前;Responses 回包 message_start 预填)
    pub inbound_model: Arc<str>,
    pub token_scope: Option<crate::http::session_tokens::TokenCacheScope>,
    /// drift 开启且父级稳定时：响应路径关联 cache usage（与 token_scope 分离）
    pub drift_usage_scope: Option<crate::http::session_tokens::DriftUsageScope>,
    /// 与 config 快照同读锁捕获的 unfit 世代;/reload 写锁内 clear 增代后旧请求 mark 丢弃
    pub unfit_generation: u64,
}

/// 按协议互斥的响应侧 replay 作用域(Responses / Kimi)
pub(crate) enum ReplayScope {
    None,
    Responses {
        cache: crate::sse::replay_cache::ReplayCache,
        key: String,
        fingerprint: String,
    },
    Kimi {
        cache: crate::sse::kimi_thinking_replay_cache::KimiThinkingReplayCache,
        key: String,
        applied: bool,
    },
}

impl ReplayScope {
    /// 401 / unfit 重试前失效缓存
    pub(super) fn invalidate_for_retry(&self) {
        match self {
            Self::Responses { cache, key, .. } => cache.invalidate(key),
            Self::Kimi { cache, key, .. } => cache.invalidate(key),
            Self::None => {}
        }
    }

    pub(super) fn stream_tap(&self) -> ReplayTap {
        match self {
            Self::None => ReplayTap::None,
            Self::Responses {
                cache,
                key,
                fingerprint,
            } => ReplayTap::Responses(cache.clone(), key.clone(), fingerprint.clone()),
            Self::Kimi {
                cache,
                key,
                applied,
            } => ReplayTap::Kimi(cache.clone(), key.clone(), *applied),
        }
    }
}

pub(crate) async fn prepare_message_request(
    state: &AppState,
    headers: &HeaderMap,
    body_bytes: &[u8],
    config_snapshot: &crate::http::ConfigSnapshot,
    inbound_query: Option<&str>,
    unfit_generation: u64,
) -> Result<PreparedMessageRequest, AppError> {
    let normalize_enabled = config_snapshot.runtime.normalize.enabled;
    let drift_enabled = config_snapshot.runtime.normalize.drift_detector;
    let drift_parent_for_usage: Option<String>;
    let log_request_body = config_snapshot.runtime.logging.request_body;
    let thinking_registry = &config_snapshot.runtime.thinking_registry;
    let request_id = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown");

    if log_request_body {
        tracing::debug!("请求体: {}", String::from_utf8_lossy(body_bytes));
    }
    let mut body_json: Value = serde_json::from_slice(body_bytes)
        .map_err(|e| AppError::bad_request(format!("请求体 JSON 解析失败: {e}")))?;

    // 1. 入站 model(复制为 String,避免借用 body_json 阻碍后续可变借用)
    let model = body_json
        .get("model")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AppError::bad_request("缺少 model 字段"))?
        .to_string();

    // 2. 路由决策(基于不可变配置快照,无须持锁)
    let providers = &config_snapshot.providers;
    let route = resolve_route(&model, providers)?;
    let payload_rules = &config_snapshot.payload_rules;

    // 3. 归一化第一遍(按协议:claude 直通全量 / 其他转换前精简)
    if normalize_enabled {
        match route.protocol {
            Protocol::Claude => {
                let counts = normalize_anthropic_full(&mut body_json, request_id);
                tracing::debug!(?counts, "normalize_anthropic_full");
            }
            _ => {
                let counts =
                    normalize_anthropic_pretransform(&mut body_json, route.protocol, request_id);
                tracing::debug!(?counts, protocol = ?route.protocol, "normalize_anthropic_pretransform");
            }
        }
    }

    // 4. 协议转换(含目标侧归一化)
    let is_stream = body_json
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let cc_session = extract_claude_code_session(headers, &body_json);
    let inbound_prompt_cache_key = body_json
        .get("prompt_cache_key")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);

    let estimated_input_tokens = if !is_stream || matches!(route.protocol, Protocol::Claude) {
        None
    } else {
        cc_session
            .as_deref()
            .and_then(|s| state.last_input_tokens.lock().ok()?.get(s))
            .or(Some(0))
    };

    let mut tool_names: Option<Arc<HashMap<String, String>>> = None;
    let mut request_fingerprint = String::new();
    let mut kimi_replay_applied = false;

    match route.protocol {
        Protocol::Claude => {
            convert_passthrough(&mut body_json, &route.upstream_model)?;
            if sanitize_passthrough_prompt(&mut body_json, &route.upstream_model) {
                tracing::debug!(
                    model = %route.upstream_model,
                    "claude 直通 system 已清洗"
                );
            }
            if clamp_passthrough_effort(&mut body_json, &route.upstream_model, thinking_registry) {
                tracing::debug!(
                    model = %route.upstream_model,
                    "claude 直通 effort 已钳制到模型支持档"
                );
            }
            // Kimi thinking 回放：Claude Code 会剥掉非 Anthropic 签名的 thinking，
            // 在第三方 Claude-compatible（Moonshot 等）多轮工具续接前补回。
            if is_kimi_thinking_replay_model(&route.upstream_model)
                && let Some(sess) = cc_session.as_deref()
            {
                let family = kimi_thinking_replay_model_family(&route.upstream_model);
                let key = format!("{family}:{sess}");
                use crate::sse::kimi_thinking_replay_cache::KimiReplayApplyOutcome;
                match state
                    .kimi_thinking_replay_cache
                    .apply_to_claude_body(&key, &mut body_json)
                {
                    KimiReplayApplyOutcome::Applied => {
                        kimi_replay_applied = true;
                        tracing::debug!(
                            session = %sess,
                            family = %family,
                            "kimi thinking replay 已注入"
                        );
                    }
                    KimiReplayApplyOutcome::Unchanged => {
                        tracing::debug!(
                            session = %sess,
                            family = %family,
                            "kimi thinking replay 账本未改写"
                        );
                    }
                    KimiReplayApplyOutcome::Miss => {}
                }
            }
            // drift 仅观测：sanitize/effort 之后，避免计费指纹造成假 system 漂移
            drift_parent_for_usage = maybe_observe_request_drift_with(
                drift_enabled,
                &state.drift,
                headers,
                &body_json,
                DriftApiKind::Anthropic,
                DriftObserveOptions {
                    tools_description: config_snapshot.runtime.normalize.drift_tools_description,
                },
            );
        }
        Protocol::OpenAiChat => {
            convert_to_openai_chat_with(&mut body_json, &route.upstream_model, thinking_registry)?;
            if normalize_enabled {
                normalize_target_post(&mut body_json, TargetShape::OpenAiChat, request_id);
            }
            // drift 仅观测：转换 + post-normalize 之后（与 normalize.enabled 独立）
            drift_parent_for_usage = maybe_observe_request_drift_with(
                drift_enabled,
                &state.drift,
                headers,
                &body_json,
                DriftApiKind::OpenAiChat,
                DriftObserveOptions {
                    tools_description: config_snapshot.runtime.normalize.drift_tools_description,
                },
            );
        }
        Protocol::OpenAiResponses => {
            let rev = convert_to_openai_responses_with(
                &mut body_json,
                &route.upstream_model,
                thinking_registry,
            )?;
            if !rev.is_empty() {
                tool_names = Some(Arc::new(rev));
            }
            if normalize_enabled {
                normalize_target_post(&mut body_json, TargetShape::OpenAiResponses, request_id);
            }
            // drift 仅观测：post-normalize 之后、replay 注入之前
            drift_parent_for_usage = maybe_observe_request_drift_with(
                drift_enabled,
                &state.drift,
                headers,
                &body_json,
                DriftApiKind::OpenAiResponses,
                DriftObserveOptions {
                    tools_description: config_snapshot.runtime.normalize.drift_tools_description,
                },
            );
            if let Some(sess) = cc_session.as_deref() {
                let key = format!("{}:{}", route.upstream_model, sess);
                if state.replay_cache.apply_to_body(
                    &key,
                    &mut body_json,
                    is_grok_model(&route.upstream_model),
                ) {
                    tracing::debug!(
                        session = %sess,
                        model = %route.upstream_model,
                        "reasoning replay 已注入"
                    );
                }
                request_fingerprint =
                    ccextra_core::convert::compute_input_prefix_fingerprint(&body_json);
            }
        }
    }

    if matches!(
        route.protocol,
        Protocol::OpenAiChat | Protocol::OpenAiResponses
    ) && let Some(key) = inbound_prompt_cache_key
    {
        body_json["prompt_cache_key"] = Value::String(key);
    }

    // 5. payload 参数覆盖
    apply_payload_overrides(&mut body_json, &model, route.protocol, payload_rules);

    let outbound_model =
        resolve_outbound_model(&mut body_json, &route.upstream_model, route.protocol);

    strip_upstream_unsupported_fields(&mut body_json, route.protocol, &outbound_model);

    // 7. 上游连接参数提取并释放读锁
    let (
        upstream_base_urls,
        mut upstream_key,
        upstream_proxy,
        provider_prompt_cache_key,
        oauth_target,
    ) = {
        let provider = route
            .provider_config(providers)
            .ok_or_else(|| AppError::new(anyhow::anyhow!("provider 未找到: {}", route.provider)))?;
        let meta = provider.metadata.as_ref();
        let oauth_target = match meta
            .and_then(|m| m.get("provider_type"))
            .map(|s| s.as_str())
        {
            Some("xai") => meta
                .and_then(|m| m.get("credential_path"))
                .cloned()
                .map(|path| OAuthRefreshTarget::Xai { path }),
            Some("codex") => meta
                .and_then(|m| m.get("credential_path"))
                .cloned()
                .map(|path| OAuthRefreshTarget::Codex { path }),
            _ => None,
        };
        (
            provider.base_urls().to_vec(),
            provider.key.clone(),
            provider.proxy_url.clone(),
            provider.prompt_cache_key,
            oauth_target,
        )
    };
    // 空 base_url 列表会让轮转循环与内部重试越界,提前拒绝
    if upstream_base_urls.is_empty() {
        return Err(AppError::new(anyhow::anyhow!(
            "provider {} 未配置 base_url",
            route.provider
        )));
    }

    // OAuth 订阅:运行时 token 校验与自动刷新;失败硬失败,不得继续打旧 token
    let (oauth_refresh, codex_account_id) =
        ensure_oauth_credentials_fresh(oauth_target, upstream_proxy.as_deref(), &mut upstream_key)
            .await?;

    // ChatGPT Codex OAuth 后端要求 stream=true(收到 stream=false 会 400):
    // 对齐 CPA codex_claude_request / codex_executor_execute,出站强制流式,
    // 客户端非流时在 deliver_response 中聚合 SSE 终态再转非流 Anthropic JSON。
    let upstream_is_stream = is_stream
        || (matches!(route.protocol, Protocol::OpenAiResponses)
            && matches!(oauth_refresh, Some(OAuthRefreshTarget::Codex { .. })));
    if upstream_is_stream && !is_stream {
        body_json["stream"] = Value::Bool(true);
    }

    // prompt_cache_key 注入
    if should_inject_prompt_cache_key(provider_prompt_cache_key, route.protocol, &outbound_model)
        && inject_prompt_cache_key(&mut body_json, cc_session.as_deref())
    {
        tracing::debug!("prompt_cache_key 已注入");
    }

    // 首发前预降级:该 (provider, model) 已有 unfit 标记时直接改 body,
    // 避免每个请求都先吃一次 400 再重试。adapt 幂等,重试路径再次调用安全。
    let registry = crate::http::unfit::global_registry();
    if registry.has_any(&route.provider, &route.upstream_model)
        && crate::http::unfit::adapt_request_for_unfit(
            &mut body_json,
            &route.provider,
            &route.upstream_model,
            registry.as_ref(),
            route.protocol,
        )
    {
        tracing::info!(
            provider = route.provider,
            model = route.upstream_model,
            "unfit: pre-adapted before first upstream send"
        );
    }

    // 诊断落盘
    dump_upstream_request(
        config_snapshot,
        headers,
        cc_session.as_deref(),
        route.protocol,
        &body_json,
    )
    .await;

    let inbound_user_agent = if matches!(route.protocol, Protocol::Claude) {
        claude_inbound_user_agent(headers)
    } else {
        None
    };
    let extra_headers = if matches!(route.protocol, Protocol::Claude) {
        // 原生 Claude 直通:最小透传(保留 UA/Stainless);转换路径不走这里
        claude_passthrough_headers(headers)
    } else if let Some(account_id) = codex_account_id.as_deref() {
        // Codex 订阅身份头 (对齐 CPA: 仅 OAuth 账号发,API key provider 无 metadata 不发)
        let mut map = HeaderMap::new();
        if let Ok(value) = axum::http::HeaderValue::from_str(account_id) {
            map.insert(
                axum::http::HeaderName::from_static("chatgpt-account-id"),
                value,
            );
        }
        map
    } else {
        HeaderMap::new()
    };

    let is_grok = is_grok_model(&outbound_model);
    let (session_id, thread_id) = if matches!(route.protocol, Protocol::OpenAiResponses) {
        (cc_session.as_deref(), extract_claude_code_thread(headers))
    } else if is_grok && matches!(route.protocol, Protocol::OpenAiChat) {
        (cc_session.as_deref(), None)
    } else {
        (None, None)
    };

    // 按协议互斥构造响应侧 replay 作用域(Responses / Kimi)
    let replay = match route.protocol {
        Protocol::OpenAiResponses => {
            session_id.map_or(ReplayScope::None, |s| ReplayScope::Responses {
                cache: state.replay_cache.clone(),
                key: format!("{}:{}", route.upstream_model, s),
                fingerprint: request_fingerprint.clone(),
            })
        }
        Protocol::Claude if is_kimi_thinking_replay_model(&route.upstream_model) => {
            cc_session.as_deref().map_or(ReplayScope::None, |s| {
                let family = kimi_thinking_replay_model_family(&route.upstream_model);
                ReplayScope::Kimi {
                    cache: state.kimi_thinking_replay_cache.clone(),
                    key: format!("{family}:{s}"),
                    applied: kimi_replay_applied,
                }
            })
        }
        _ => ReplayScope::None,
    };

    let compress = extra_headers.contains_key("chatgpt-account-id");
    let encoded_body = crate::upstream::encode_request_body(route.protocol, &body_json, compress)
        .await
        .map_err(AppError::new)?;

    Ok(PreparedMessageRequest {
        route,
        body_json,
        encoded_body,
        is_stream,
        upstream_is_stream,
        upstream_base_urls,
        active_base_url: None,
        upstream_key,
        upstream_proxy,
        oauth_refresh,
        session_id: session_id.map(str::to_string),
        thread_id,
        extra_headers,
        inbound_user_agent: inbound_user_agent.map(str::to_string),
        inbound_query: inbound_query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_string),
        estimated_input_tokens,
        tool_names,
        replay,
        inbound_model: Arc::from(model.as_str()),
        token_scope: session_id
            .map(|session| (Arc::clone(&state.last_input_tokens), session.to_string())),
        drift_usage_scope: drift_parent_for_usage.map(|parent| (state.drift.clone(), parent)),
        unfit_generation,
    })
}

/// OAuth 订阅:运行时 token 校验与自动刷新;失败硬失败,不得继续打旧 token。
/// 返回 (401 重试用的刷新目标, Codex 订阅账号 id)。
async fn ensure_oauth_credentials_fresh(
    target: Option<OAuthRefreshTarget>,
    upstream_proxy: Option<&str>,
    upstream_key: &mut String,
) -> Result<(Option<OAuthRefreshTarget>, Option<String>), AppError> {
    let Some(target) = target else {
        return Ok((None, None));
    };
    let mut codex_account_id: Option<String> = None;

    match &target {
        OAuthRefreshTarget::Xai { path } => {
            let fresh_cred = crate::xai::ensure_credential_fresh(
                std::path::Path::new(path),
                upstream_proxy,
                None,
            )
            .await
            .map_err(|e| {
                AppError::unauthorized(format!("xAI 凭证刷新失败,拒绝使用旧 token: {e}"))
            })?;
            *upstream_key = fresh_cred.access_token;
        }
        OAuthRefreshTarget::Codex { path } => {
            let fresh_cred = crate::codex::ensure_credential_fresh(
                std::path::Path::new(path),
                upstream_proxy,
                None,
            )
            .await
            .map_err(|e| {
                AppError::unauthorized(format!("Codex 凭证刷新失败,拒绝使用旧 token: {e}"))
            })?;
            *upstream_key = fresh_cred.access_token;
            if !fresh_cred.account_id.is_empty() {
                codex_account_id = Some(fresh_cred.account_id);
            }
        }
    }

    Ok((Some(target), codex_account_id))
}

/// payload 覆盖之后按目标上游剥离不支持的字段(GPT Codex OAuth / Grok Responses /
/// OpenAI Chat 守卫 / StripPromptCacheRetention)。
fn strip_upstream_unsupported_fields(
    body_json: &mut Value,
    protocol: Protocol,
    outbound_model: &str,
) {
    if matches!(protocol, Protocol::OpenAiResponses) && is_gpt_model(outbound_model) {
        if let Some(obj) = body_json.as_object_mut() {
            // ChatGPT Codex OAuth 拒收采样/兼容字段(对齐 CPA delete + sub2api
            // openAICodexOAuthUnsupportedFields);须在 payload_overrides 之后剥,
            // 否则 *gpt* 规则注入的 temperature 等会打到订阅上游 400。
            for key in [
                "previous_response_id",
                "generate",
                "safety_identifier",
                "stream_options",
                "max_output_tokens",
                "max_completion_tokens",
                "temperature",
                "top_p",
                "frequency_penalty",
                "presence_penalty",
                "chat_template_kwargs",
                "user",
                "metadata",
                "truncation",
                "stop_sequences",
                "background",
            ] {
                obj.remove(key);
            }
            // 空 instructions 对齐 CPA DeleteBytes:省略而非发 ""
            if obj.get("instructions").and_then(|v| v.as_str()) == Some("") {
                obj.remove("instructions");
            }
        }
        if sanitize_gpt_reasoning_items(body_json) {
            tracing::debug!("已清理无效 GPT reasoning encrypted_content");
        }
    }

    // Grok Responses:对齐 CPA xai_executor 明确 DeleteBytes 的字段;
    // 保留 temperature/top_p/max_output_tokens(CPA preserveXAIResponsesOutputControls /
    // 原生 ModelEntry 可带采样)。须在 payload_overrides 之后。
    if matches!(protocol, Protocol::OpenAiResponses)
        && is_grok_model(outbound_model)
        && let Some(obj) = body_json.as_object_mut()
    {
        for key in [
            "previous_response_id",
            "prompt_cache_retention",
            "safety_identifier",
            "stream_options",
            "stop",
        ] {
            obj.remove(key);
        }
        // 对齐 sub2api aff181087:xAI ModelInput 解码要求每个 reasoning 项带 summary 数组
        if ensure_grok_reasoning_summary(body_json) {
            tracing::debug!("已为 Grok reasoning 项补 summary: []");
        }
    }

    // OpenAI Chat:payload 后再守卫(kimi 温度 / 非 qwen|glm 剥 tool_stream / MCT 键对齐)
    if matches!(protocol, Protocol::OpenAiChat) {
        sanitize_openai_chat_after_payload(body_json, outbound_model);
    }

    // 6. 对齐 StripPromptCacheRetention
    if !matches!(protocol, Protocol::Claude) {
        body_json
            .as_object_mut()
            .map(|m| m.remove("prompt_cache_retention"));
    }
}

impl PreparedMessageRequest {
    pub(super) async fn reencode_body(&mut self) -> Result<(), AppError> {
        let compress = self.extra_headers.contains_key("chatgpt-account-id");
        self.encoded_body =
            crate::upstream::encode_request_body(self.route.protocol, &self.body_json, compress)
                .await
                .map_err(AppError::new)?;
        Ok(())
    }

    /// Codex 401 刷新后写入 chatgpt-account-id。
    /// 初始无该头时 body 未压;补头后 compress 变 true,须 reencode,
    /// 否则重试仍发明文却声明 Content-Encoding: zstd。已有头则只更新值。
    pub(super) async fn apply_codex_account_id_after_refresh(
        &mut self,
        account_id: &str,
    ) -> Result<(), AppError> {
        if account_id.is_empty() {
            return Ok(());
        }
        let compress_became_true = !self.extra_headers.contains_key("chatgpt-account-id");
        let Ok(value) = axum::http::HeaderValue::from_str(account_id) else {
            return Ok(());
        };
        self.extra_headers.insert(
            axum::http::HeaderName::from_static("chatgpt-account-id"),
            value,
        );
        if compress_became_true {
            self.reencode_body().await?;
        }
        Ok(())
    }

    pub(super) fn upstream_request<'a>(
        &'a self,
        base_url: &'a str,
        user_agents: &'a crate::http::UserAgentSet,
    ) -> crate::upstream::UpstreamRequest<'a> {
        crate::upstream::UpstreamRequest {
            base_url,
            api_key: &self.upstream_key,
            protocol: self.route.protocol,
            provider_proxy: self.upstream_proxy.as_deref(),
            body_bytes: self.encoded_body.clone(),
            body: &self.body_json,
            is_stream: self.upstream_is_stream,
            session_id: self.session_id.as_deref(),
            thread_id: self.thread_id.as_deref(),
            extra_headers: &self.extra_headers,
            user_agents,
            inbound_user_agent: self.inbound_user_agent.as_deref(),
            query: self.inbound_query.as_deref(),
        }
    }

    pub(super) async fn send_retry(
        &self,
        client: &crate::upstream::UpstreamClient,
        user_agents: &crate::http::UserAgentSet,
    ) -> anyhow::Result<UpstreamResponse> {
        let base_url = self
            .active_base_url
            .as_deref()
            .unwrap_or(&self.upstream_base_urls[0]);
        client
            .request_encoded(self.upstream_request(base_url, user_agents))
            .await
    }

    /// 上游 401 后强制刷新被拒 token。
    /// Ok(true)=已换新 access_token;Ok(false)=非 OAuth/无可刷新目标;Err=刷新失败(硬失败)。
    pub(super) async fn refresh_rejected_token(&mut self) -> Result<bool, AppError> {
        let Some(target) = self.oauth_refresh.clone() else {
            return Ok(false);
        };
        let rejected = self.upstream_key.clone();
        let proxy = self.upstream_proxy.as_deref();
        match target {
            OAuthRefreshTarget::Codex { path } => {
                let fresh = crate::codex::ensure_credential_fresh(
                    std::path::Path::new(&path),
                    proxy,
                    Some(&rejected),
                )
                .await
                .map_err(|e| {
                    AppError::unauthorized(format!("Codex 401 后刷新失败,拒绝使用旧 token: {e}"))
                })?;
                self.upstream_key = fresh.access_token;
                self.apply_codex_account_id_after_refresh(&fresh.account_id)
                    .await?;
                Ok(true)
            }
            OAuthRefreshTarget::Xai { path } => {
                let fresh = crate::xai::ensure_credential_fresh(
                    std::path::Path::new(&path),
                    proxy,
                    Some(&rejected),
                )
                .await
                .map_err(|e| {
                    AppError::unauthorized(format!("xAI 401 后刷新失败,拒绝使用旧 token: {e}"))
                })?;
                self.upstream_key = fresh.access_token;
                Ok(true)
            }
        }
    }
}
