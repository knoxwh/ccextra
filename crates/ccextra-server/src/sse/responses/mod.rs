// OpenAI responses API SSE → Anthropic messages SSE 状态机
//
// 对齐响应转换语义:
// - reasoning_summary_text.delta 流式转 thinking_delta(思考过程可见)
// - output_item.done(reasoning)用 encrypted_content 发 signature_delta 收尾,
//   下一轮请求侧把 thinking.signature 转回 reasoning.encrypted_content,闭环
// - function_call 完整流式状态机(对齐 codexFunctionCallStream:index 队列、
//   ActiveFunctionCall 串行、arguments delta 缓冲、并行调用 defer 防交错)
// - web_search_call → server_tool_use + web_search_tool_result
// - 工具名还原(请求侧超长名缩短,响应侧 buildReverseMap 还原原名)
// - usage 扣减 cached_tokens;stop_reason 走统一映射表;空轮次合成空 text 块

pub mod compensations;
pub mod function_call;
pub mod state_machine;
pub mod thinking;
pub mod web_search;

#[cfg(test)]
mod tests;

use async_stream::stream;
use bytes::Bytes;
use futures::Stream;
use std::collections::HashMap;
use std::sync::Arc;

use super::SseStreamPin;
use super::parser::SseParser;
use state_machine::ResponsesRelay;

// Re-exports for server crate (including non_stream.rs)
pub use compensations::{
    codex_stop_reason, is_terminal_empty_incomplete, map_stop_reason, sanitize_tool_id,
    stop_sequence,
};
pub use web_search::web_search_result_content;

/// message_start 的 model 末级兜底:仅当入站预填与上游 response.model 都为空时使用。
/// 正常 Responses 路径应传入站别名,避免 UI 误显为 Anthropic Opus。
const FALLBACK_MODEL: &str = "claude-opus-4-1-20250805";
/// 同一 reasoning item 多个 summary part 的分隔符(对齐 codexThinkingSummaryPartSeparator)
const SUMMARY_PART_SEPARATOR: &str = "\n\n";

/// Responses SSE 流内旁路观察者集合:与状态机共享单次 SSE 分帧与单次 JSON 解析,
/// 避免在流外部套多层 `SseParser` / `serde_json::from_str`。
#[derive(Default)]
pub(crate) struct ResponsesStreamObservers {
    token_scope: Option<crate::http::session_tokens::TokenCacheScope>,
    drift_usage_scope: Option<crate::http::session_tokens::DriftUsageScope>,
    replay: Option<crate::sse::replay_cache::ResponsesReplayObserver>,
    drift_done: bool,
}

impl ResponsesStreamObservers {
    pub(crate) fn new(
        token_scope: Option<crate::http::session_tokens::TokenCacheScope>,
        drift_usage_scope: Option<crate::http::session_tokens::DriftUsageScope>,
        replay: Option<crate::sse::replay_cache::ResponsesReplayObserver>,
    ) -> Self {
        Self {
            token_scope,
            drift_usage_scope,
            replay,
            drift_done: false,
        }
    }

    pub(crate) fn observe_borrowed(&mut self, event_name: Option<&str>, root: &serde_json::Value) {
        if let Some(scope) = self.token_scope.as_ref() {
            crate::http::session_tokens::record_responses_input_tokens(scope, root);
        }
        if !self.drift_done
            && let Some((drift, parent)) = self.drift_usage_scope.as_ref()
            && let Some((cache_read, cache_creation)) =
                crate::http::session_tokens::extract_responses_cache_usage(root)
        {
            ccextra_core::cache_stabilization::observe_cache_usage(
                drift,
                parent,
                cache_read,
                cache_creation,
            );
            self.drift_done = true;
        }
        if let Some(replay) = self.replay.as_mut() {
            replay.observe_non_terminal(event_name, root);
        }
    }

    pub(crate) fn finish_completed_owned(
        &mut self,
        event_name: Option<&str>,
        root: serde_json::Value,
    ) {
        if let Some(replay) = self.replay.as_mut()
            && crate::sse::replay_cache::responses_event_type(event_name, &root)
                == Some("response.completed")
        {
            replay.store_completed_owned(root);
        }
    }
}

/// OpenAI responses → Anthropic SSE 状态机(realtime)
///
/// `inbound_model`: 客户端请求的 model 别名(如 gpt-6.1-sol),预填 message_start;
/// 上游若回非空 response.model 仍会覆盖。
pub fn relay_responses_to_anthropic<S>(
    stream: S,
    estimated_input_tokens: Option<usize>,
    tool_names: Option<Arc<HashMap<String, String>>>,
    inbound_model: Option<&str>,
) -> SseStreamPin
where
    S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    relay_responses_to_anthropic_with_observers(
        stream,
        estimated_input_tokens,
        tool_names,
        inbound_model,
        ResponsesStreamObservers::default(),
    )
}

/// OpenAI responses → Anthropic SSE 状态机(单次 SSE + 单次 JSON 解析,同时驱动旁路观察者)。
pub(crate) fn relay_responses_to_anthropic_with_observers<S>(
    stream: S,
    estimated_input_tokens: Option<usize>,
    tool_names: Option<Arc<HashMap<String, String>>>,
    inbound_model: Option<&str>,
    mut observers: ResponsesStreamObservers,
) -> SseStreamPin
where
    S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    let mut stream = Box::pin(stream);
    let mut parser = SseParser::new();
    let mut relay =
        ResponsesRelay::new(estimated_input_tokens, inbound_model).with_tool_names(tool_names);

    Box::pin(stream! {
        loop {
            let chunk = match crate::sse::next_upstream_chunk(&mut stream).await {
                Ok(Some(Ok(c))) => c,
                Ok(Some(Err(e))) => {
                    for out in relay.stream_timeout_error(&e.to_string()) {
                        yield Ok(out);
                    }
                    return;
                }
                Ok(None) => break,
                Err(msg) => {
                    for out in relay.stream_timeout_error(msg) {
                        yield Ok(out);
                    }
                    return;
                }
            };
            for ev in parser.push(&chunk) {
                if relay.finished {
                    break;
                }
                let Ok(root) = serde_json::from_str::<serde_json::Value>(&ev.data) else {
                    continue;
                };
                let outs = relay.process_parsed(&ev, &root);
                if !outs.iter().any(|f| f.starts_with(b"event: error\n")) {
                    observers.observe_borrowed(ev.event.as_deref(), &root);
                    observers.finish_completed_owned(ev.event.as_deref(), root);
                }
                for out in outs {
                    yield Ok(out);
                }
                if relay.finished {
                    break;
                }
            }
            // 终态事件已完整下发后不再等上游 EOF(对齐 sub2api 277aa1411:
            // keep-alive/HTTP2 复用连接上上游可能拖延关流,空等只拉长尾延迟;
            // finished 后事件本就被忽略,提前结束无语义差异)
            if relay.finished {
                break;
            }
        }
        for ev in parser.finish() {
            if relay.finished {
                break;
            }
            let Ok(root) = serde_json::from_str::<serde_json::Value>(&ev.data) else {
                continue;
            };
            let outs = relay.process_parsed(&ev, &root);
            if !outs.iter().any(|f| f.starts_with(b"event: error\n")) {
                observers.observe_borrowed(ev.event.as_deref(), &root);
                observers.finish_completed_owned(ev.event.as_deref(), root);
            }
            for out in outs {
                yield Ok(out);
            }
            if relay.finished {
                break;
            }
        }
        // EOF 兜底:未见 Responses 终态的残缺流由状态机转 error。
        for out in relay.finish() {
            yield Ok(out);
        }
    })
}
