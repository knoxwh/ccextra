use bytes::Bytes;
use ccextra_core::route::Protocol;
use futures::StreamExt;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

use crate::sse::SseStreamPin;
use crate::sse::kimi_thinking_replay_cache::KimiStreamReplayExtractor;
use crate::sse::replay_cache::StreamReplayExtractor;
use crate::upstream::UpstreamResponse;

use super::prepare::PreparedMessageRequest;

/// 流式响应旁路提取 replay 的作用域;按协议互斥(Responses / Kimi)
pub(super) enum ReplayTap {
    None,
    /// (cache, key, request_fingerprint)
    Responses(crate::sse::replay_cache::ReplayCache, String, String),
    /// Kimi thinking:(cache, key, replay_applied)
    Kimi(
        crate::sse::kimi_thinking_replay_cache::KimiThinkingReplayCache,
        String,
        bool,
    ),
}

/// 每个上游 SSE 字节块喂给 replay 提取器
type ReplayPush = Box<dyn FnMut(&[u8]) + Send>;

struct RelayParams {
    protocol: Protocol,
    estimated_input_tokens: Option<usize>,
    tool_names: Option<Arc<HashMap<String, String>>>,
    replay_tap: ReplayTap,
    /// 客户端入站 model 别名(Responses message_start 预填)
    inbound_model: Option<Arc<str>>,
    token_scope: Option<crate::http::session_tokens::TokenCacheScope>,
    drift_usage_scope: Option<crate::http::session_tokens::DriftUsageScope>,
}

/// 按协议旁路提取 replay：Responses 走单次 SSE + 单次 JSON 解析合流路径；
/// 其他协议沿用外层 tap 包装。
fn relay_with_replay_tap<S>(stream: S, params: RelayParams) -> SseStreamPin
where
    S: futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    if matches!(params.protocol, Protocol::OpenAiResponses) {
        let replay = match params.replay_tap {
            ReplayTap::Responses(cache, key, request_fingerprint) => {
                Some(crate::sse::replay_cache::ResponsesReplayObserver::new(
                    cache,
                    key,
                    request_fingerprint,
                ))
            }
            ReplayTap::None | ReplayTap::Kimi(..) => None,
        };
        let observers = crate::sse::responses::ResponsesStreamObservers::new(
            params.token_scope,
            params.drift_usage_scope,
            replay,
        );
        return crate::sse::with_idle_keepalive(
            crate::sse::responses::relay_responses_to_anthropic_with_observers(
                stream,
                params.estimated_input_tokens,
                params.tool_names,
                params.inbound_model.as_deref(),
                observers,
            ),
        );
    }
    let stream =
        crate::http::session_tokens::tap_input_tokens(stream, params.protocol, params.token_scope);
    let stream = crate::http::session_tokens::tap_drift_cache_usage(
        stream,
        params.protocol,
        params.drift_usage_scope,
    );
    let mut push: ReplayPush = match params.replay_tap {
        ReplayTap::None => Box::new(|_| {}),
        ReplayTap::Responses(cache, key, request_fingerprint) => {
            let mut extractor = StreamReplayExtractor::new(cache, key, request_fingerprint);
            Box::new(move |bytes| extractor.push(bytes))
        }
        ReplayTap::Kimi(cache, key, applied) => {
            let mut extractor = KimiStreamReplayExtractor::new(cache, key, applied);
            Box::new(move |bytes| extractor.push(bytes))
        }
    };
    let stream = stream.inspect(move |item| {
        if let Ok(bytes) = item {
            push(bytes);
        }
    });
    crate::sse::relay(
        params.protocol,
        stream,
        params.estimated_input_tokens,
        params.tool_names,
        params.inbound_model.as_deref(),
    )
}

/// 首个转换帧已是 error 时，尚未向客户端发字节，可安全重试上游一次。
pub(super) fn is_initial_sse_error(frame: &Bytes) -> bool {
    frame.starts_with(b"event: error\n")
}

/// SSE 注释行帧(如心跳 `: keepalive\n\n`):保活占位,无业务语义。
fn is_sse_comment_frame(frame: &Bytes) -> bool {
    frame.starts_with(b":")
}

/// 跳过心跳注释帧,等到首个业务帧(或 error/EOF)。
/// 心跳由 `with_idle_keepalive` 注入;首帧前触发时会骗过首帧错误检测,
/// 提前提交 200 丧失重试窗口(codex/grok 的 eventsource 同样丢弃注释帧)。
pub(super) async fn next_business_frame(
    out: &mut SseStreamPin,
) -> Option<Result<Bytes, std::io::Error>> {
    loop {
        match out.next().await {
            Some(Ok(frame)) if is_sse_comment_frame(&frame) => {}
            other => return other,
        }
    }
}

/// 从首帧 error 事件提取 error.message(提取失败回退原始文本)。
pub(super) fn initial_sse_error_message(frame: &Bytes) -> String {
    let text = String::from_utf8_lossy(frame);
    text.lines()
        .find_map(|line| line.strip_prefix("data: "))
        .and_then(|data| serde_json::from_str::<Value>(data).ok())
        .and_then(|v| {
            v.pointer("/error/message")
                .and_then(|m| m.as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| text.trim().to_string())
}

pub(super) fn prepend_sse_frame(
    first: Result<Bytes, std::io::Error>,
    rest: SseStreamPin,
) -> SseStreamPin {
    Box::pin(futures::stream::once(async move { first }).chain(rest))
}

/// 流式成功:按协议挂 replay 旁路并接 SSE 状态机。
pub(super) fn build_stream_relay(
    prepared: &PreparedMessageRequest,
    upstream: UpstreamResponse,
) -> SseStreamPin {
    relay_with_replay_tap(
        upstream.body.bytes_stream(),
        RelayParams {
            protocol: prepared.route.protocol,
            estimated_input_tokens: prepared.estimated_input_tokens,
            tool_names: prepared.tool_names.clone(),
            replay_tap: prepared.replay.stream_tap(),
            inbound_model: Some(Arc::clone(&prepared.inbound_model)),
            token_scope: prepared.token_scope.clone(),
            drift_usage_scope: prepared.drift_usage_scope.clone(),
        },
    )
}
