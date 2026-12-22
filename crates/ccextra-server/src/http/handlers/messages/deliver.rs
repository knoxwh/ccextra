use axum::{body::Body, http::header, response::Response};
use bytes::Bytes;
use ccextra_core::cache_stabilization::observe_cache_usage;
use ccextra_core::convert::{is_thinking_signature_invalid, trim_encrypted_reasoning_items};
use ccextra_core::route::Protocol;
use serde_json::{Value, json};

use crate::http::AppState;
use crate::http::error::{AppError, to_anthropic_error};
use crate::upstream::UpstreamResponse;

use super::execute::{ExecutedUpstream, UpstreamErrorState, build_sse_response};
use super::prepare::{PreparedMessageRequest, ReplayScope};
use super::relay::build_stream_relay;

/// 上游非 2xx 恢复链路:401 刷新重试 / unfit 自适应降级 / 账本清理 / encrypted reasoning 剥离。
/// 返回 `Ok(Ok(resp))` 表示重试已拿到 2xx;`Ok(Err(response))` 表示已构好最终 Anthropic 错误响应。
async fn recover_upstream_error(
    prepared: &mut PreparedMessageRequest,
    failed: UpstreamResponse,
    upstream_client: &crate::upstream::UpstreamClient,
    user_agents: &crate::http::UserAgentSet,
) -> Result<Result<UpstreamResponse, Response>, AppError> {
    let mut err = UpstreamErrorState::from_response(failed).await?;

    // 上游 401:OAuth 凭证强制刷新后重试一次;刷新失败硬失败,不得继续打旧 token
    if err.status.as_u16() == 401 && prepared.refresh_rejected_token().await? {
        tracing::info!(
            protocol = ?prepared.route.protocol,
            provider = %prepared.route.provider,
            "上游 401,凭证已刷新,重试一次"
        );
        prepared.replay.invalidate_for_retry();
        if let Some(ok) = err.retry(prepared, upstream_client, user_agents).await? {
            return Ok(Ok(ok));
        }
    }

    // Unfit 探测与自适应降级(对齐 magpie gateway.go:3440-3490)
    if err.is_bad_request_body() {
        let err_text = String::from_utf8_lossy(&err.bytes);
        if let Some(kind) =
            crate::http::unfit::detect_unfit_from_error(err.status.as_u16(), &err_text)
        {
            let registry = crate::http::unfit::global_registry();
            registry.mark(
                &prepared.route.provider,
                &prepared.route.upstream_model,
                kind,
                prepared.unfit_generation,
            );
            // 原地修复请求并重试
            if crate::http::unfit::adapt_request_for_unfit(
                &mut prepared.body_json,
                &prepared.route.provider,
                &prepared.route.upstream_model,
                registry.as_ref(),
                prepared.route.protocol,
            ) {
                tracing::info!(
                    provider = prepared.route.provider,
                    model = prepared.route.upstream_model,
                    kind = ?kind,
                    "unfit detected, retrying with adapted request"
                );
                prepared.reencode_body().await?;
                prepared.replay.invalidate_for_retry();
                if let Some(ok) = err.retry(prepared, upstream_client, user_agents).await? {
                    return Ok(Ok(ok));
                }
            }
        }
    }

    // Kimi：注入后仍 400/422 → 清账本（对齐 CPA shouldClearKimiThinkingReplayAfterError）
    if err.is_bad_request_body()
        && let ReplayScope::Kimi {
            cache,
            key,
            applied: true,
        } = &prepared.replay
    {
        tracing::warn!(
            protocol = ?prepared.route.protocol,
            "kimi thinking replay 注入后上游 400/422,清空账本"
        );
        cache.invalidate(key);
    }

    if err.is_bad_request_body()
        && matches!(prepared.route.protocol, Protocol::OpenAiResponses)
        && is_thinking_signature_invalid(&err.bytes)
        && trim_encrypted_reasoning_items(&mut prepared.body_json)
    {
        tracing::warn!(
            protocol = ?prepared.route.protocol,
            "invalid_encrypted_content,剥离 reasoning 后重试一次"
        );
        prepared.reencode_body().await?;
        if let ReplayScope::Responses { cache, key, .. } = &prepared.replay {
            cache.invalidate(key);
        }
        if let Some(ok) = err.retry(prepared, upstream_client, user_agents).await? {
            return Ok(Ok(ok));
        }
    }

    Ok(Err(build_upstream_error_response(
        err.status,
        &err.bytes,
        err.truncated,
        err.retry_after,
    )?))
}

pub(crate) async fn deliver_response(
    state: &AppState,
    prepared: &mut PreparedMessageRequest,
    executed: ExecutedUpstream,
    upstream_client: &crate::upstream::UpstreamClient,
    user_agents: &crate::http::UserAgentSet,
) -> Result<Response, AppError> {
    let upstream = match executed {
        ExecutedUpstream::Preloaded { status, stream } => {
            prepared.body_json = Value::Null;
            return build_sse_response(status, stream);
        }
        ExecutedUpstream::Raw(resp) if resp.status.is_success() => *resp,
        ExecutedUpstream::Raw(failed) => {
            match recover_upstream_error(prepared, *failed, upstream_client, user_agents).await? {
                Ok(recovered) => recovered,
                Err(error_response) => return Ok(error_response),
            }
        }
    };
    // 所有可能触发重试/重编码的路径（401、unfit、encrypted reasoning）已结束，
    // 响应读取与转发期间不再需要 body_json，立即释放树内存。
    prepared.body_json = Value::Null;
    let status = upstream.status;

    // 响应转换
    if prepared.is_stream {
        let out = build_stream_relay(prepared, upstream);
        build_sse_response(status, out)
    } else {
        let (converted, raw_body_bytes) = if prepared.upstream_is_stream
            && matches!(prepared.route.protocol, Protocol::OpenAiResponses)
        {
            use crate::sse::non_stream::{
                CollectedResponsesSse, SseCollectError, collect_responses_sse_terminal,
            };
            match collect_responses_sse_terminal(upstream.body.bytes_stream()).await {
                Ok(CollectedResponsesSse::Terminal(terminal)) => {
                    let converted = convert_non_stream_success(prepared, &terminal);
                    if converted.as_ref().is_some_and(|out| {
                        out.get("type").and_then(|t| t.as_str()) != Some("error")
                    }) {
                        observe_non_stream_success(prepared, &terminal);
                        record_non_stream_input_tokens(state, prepared, &terminal);
                    }
                    let fallback = if converted.is_none() {
                        Bytes::from(terminal.to_string())
                    } else {
                        Bytes::new()
                    };
                    (converted, fallback)
                }
                Ok(CollectedResponsesSse::Error(err_json)) => (Some(err_json), Bytes::new()),
                Err(SseCollectError::Idle(msg)) => {
                    return Err(AppError::with_status(
                        axum::http::StatusCode::GATEWAY_TIMEOUT,
                        format!("上游响应读取停顿: {msg}"),
                    ));
                }
                Err(SseCollectError::Transport(e)) => {
                    return Err(AppError::with_status(
                        axum::http::StatusCode::BAD_GATEWAY,
                        format!("读上游 Responses SSE 失败: {e}"),
                    ));
                }
                Err(SseCollectError::IncompleteEof) => {
                    return Err(AppError::with_status(
                        axum::http::StatusCode::BAD_GATEWAY,
                        "上游 Responses SSE 流在终态前中断".to_string(),
                    ));
                }
            }
        } else {
            let body_bytes = crate::limits::read_success_body_or_anthropic(upstream.body).await?;
            // 成功 body 只解析一次,供 replay / Kimi / drift / 协议转换复用
            let parsed: Option<Value> = serde_json::from_slice(&body_bytes).ok();
            if let Some(ref v) = parsed {
                observe_non_stream_success(prepared, v);
            }
            let converted = match parsed {
                Some(v) => {
                    record_non_stream_input_tokens(state, prepared, &v);
                    convert_non_stream_success(prepared, &v)
                }
                None => None,
            };
            (converted, body_bytes)
        };
        // 对齐 CPA 7f2f17d7:转换层产出的 Claude api_error(如 MALFORMED)抬 502 供客户端重试
        if let Some(out) = converted.as_ref()
            && out.get("type").and_then(|t| t.as_str()) == Some("error")
        {
            let msg = out
                .pointer("/error/message")
                .and_then(|m| m.as_str())
                .unwrap_or("upstream translated api_error")
                .to_string();
            let payload = serde_json::to_vec(out).unwrap_or_else(|_| {
                serde_json::to_vec(&serde_json::json!({
                    "type": "error",
                    "error": {"type": "api_error", "message": msg}
                }))
                .unwrap_or_default()
            });
            return Response::builder()
                .status(axum::http::StatusCode::BAD_GATEWAY)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload))
                .map_err(|e| AppError::new(anyhow::anyhow!("构造响应失败: {e}")));
        }
        // 非 Claude 协议必须转换:converted 为 None 表示转换层无输出(非法 JSON、
        // 缺 choices/response 等形状问题),不得原样透传上游字节(客户端收到非 Anthropic
        // 形状且状态码 200)。
        let payload = if !matches!(prepared.route.protocol, Protocol::Claude) {
            match converted.and_then(|out| serde_json::to_vec(&out).ok()) {
                Some(bytes) => Bytes::from(bytes),
                None => {
                    let preview =
                        String::from_utf8_lossy(&raw_body_bytes[..raw_body_bytes.len().min(200)]);
                    return Err(AppError::with_status(
                        axum::http::StatusCode::BAD_GATEWAY,
                        format!(
                            "上游返回 200 但响应无法转换为 Anthropic 形状(前 200 字节): {preview}"
                        ),
                    ));
                }
            }
        } else {
            converted
                .and_then(|out| serde_json::to_vec(&out).ok())
                .map(Bytes::from)
                .unwrap_or(raw_body_bytes)
        };
        Ok(Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload))
            .map_err(|e| AppError::new(anyhow::anyhow!("构造响应失败: {e}")))?)
    }
}

/// Responses 响应既可能是 REST 顶层对象(`object=="response"`),也可能是 SSE 终态信封
/// (`type=="response.completed"|"response.incomplete"`,内嵌 `response`):统一解包取 usage 所在节点。
fn responses_usage_root(v: &Value) -> &Value {
    if matches!(
        v.get("type").and_then(|t| t.as_str()),
        Some("response.completed" | "response.incomplete")
    ) && let Some(resp) = v.get("response")
    {
        resp
    } else {
        v
    }
}

/// 非流成功旁路:Responses/Kimi replay 落账与 drift cache usage 观测(只读响应)。
fn observe_non_stream_success(prepared: &PreparedMessageRequest, v: &Value) {
    match &prepared.replay {
        ReplayScope::Responses {
            cache,
            key,
            fingerprint,
        } if v.get("type").and_then(|t| t.as_str()) == Some("response.completed") => {
            cache.store_from_completed(key, v, fingerprint);
        }
        ReplayScope::Responses {
            cache,
            key,
            fingerprint,
        } if v.get("object").and_then(|o| o.as_str()) == Some("response") => {
            let wrapped = json!({"response": v});
            cache.store_from_completed(key, &wrapped, fingerprint);
        }
        ReplayScope::Kimi { cache, key, .. } => {
            cache.store_from_message_response(key, v);
        }
        ReplayScope::None | ReplayScope::Responses { .. } => {}
    }
    if let Some((drift, parent)) = prepared.drift_usage_scope.as_ref() {
        let (cache_read, cache_creation) = match prepared.route.protocol {
            Protocol::Claude => (
                v.pointer("/usage/cache_read_input_tokens")
                    .and_then(|t| t.as_i64())
                    .unwrap_or(0),
                v.pointer("/usage/cache_creation_input_tokens")
                    .and_then(|t| t.as_i64())
                    .unwrap_or(0),
            ),
            Protocol::OpenAiChat => (
                v.pointer("/usage/prompt_tokens_details/cached_tokens")
                    .and_then(|t| t.as_i64())
                    .unwrap_or(0),
                v.pointer("/usage/prompt_tokens_details/cache_write_tokens")
                    .or_else(|| v.pointer("/usage/prompt_tokens_details/cache_creation_tokens"))
                    .and_then(|t| t.as_i64())
                    .unwrap_or(0),
            ),
            Protocol::OpenAiResponses => {
                let r = responses_usage_root(v);
                (
                    r.pointer("/usage/input_tokens_details/cached_tokens")
                        .and_then(|t| t.as_i64())
                        .unwrap_or(0),
                    r.pointer("/usage/input_tokens_details/cache_write_tokens")
                        .or_else(|| r.pointer("/usage/input_tokens_details/cache_creation_tokens"))
                        .and_then(|t| t.as_i64())
                        .unwrap_or(0),
                )
            }
        };
        observe_cache_usage(drift, parent, cache_read, cache_creation);
    }
}

/// 非流成功:按协议提取 input tokens 写会话缓存(供后续流式 message_start 占位)。
fn record_non_stream_input_tokens(state: &AppState, prepared: &PreparedMessageRequest, v: &Value) {
    if let Some(sid) = prepared.session_id.as_deref() {
        let input_tokens = match prepared.route.protocol {
            Protocol::OpenAiChat => v.pointer("/usage/prompt_tokens").and_then(|t| t.as_i64()),
            Protocol::OpenAiResponses => responses_usage_root(v)
                .pointer("/usage/input_tokens")
                .and_then(|t| t.as_i64()),
            Protocol::Claude => None,
        };
        if let Some(tokens) = input_tokens
            && tokens > 0
        {
            let _ = state
                .last_input_tokens
                .lock()
                .ok()
                .map(|mut cache| cache.insert(sid.to_string(), tokens as usize));
        }
    }
}

/// 非流成功:按协议把上游 JSON 转回 Anthropic message;Claude 直通返回 None。
fn convert_non_stream_success(prepared: &PreparedMessageRequest, v: &Value) -> Option<Value> {
    match prepared.route.protocol {
        Protocol::Claude => None,
        Protocol::OpenAiChat => crate::sse::non_stream::openai_chat_to_anthropic(v),
        Protocol::OpenAiResponses => {
            crate::sse::non_stream::responses_to_anthropic(v, prepared.tool_names.as_deref())
        }
    }
}

/// 上游最终失败:转 Anthropic error 形状,透传/补齐 Retry-After。
pub(super) fn build_upstream_error_response(
    final_status: axum::http::StatusCode,
    final_bytes: &[u8],
    final_truncated: bool,
    retry_after: Option<std::time::Duration>,
) -> Result<Response, AppError> {
    let body = if final_truncated {
        serde_json::to_vec(&json!({
            "type": "error",
            "error": {
                "type": "api_error",
                "message": format!(
                    "上游错误 body 超过 256 KiB 上限,已截断(status {})",
                    final_status.as_u16()
                )
            }
        }))
        .unwrap_or_default()
    } else {
        to_anthropic_error(final_bytes, final_status)
    };
    let mut builder = Response::builder()
        .status(final_status)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(ra) = retry_after {
        builder = builder.header("retry-after", ra.as_secs());
    }
    builder
        .body(Body::from(body))
        .map_err(|e| AppError::new(anyhow::anyhow!("构造错误响应失败: {e}")))
}
