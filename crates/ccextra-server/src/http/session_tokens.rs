use std::collections::HashMap;
use std::time::{Duration, Instant};

const CAPACITY: usize = 512;
const TTL: Duration = Duration::from_mins(30);

type Entry = (usize, Instant, u64);

pub(crate) type TokenCacheScope = (std::sync::Arc<std::sync::Mutex<SessionTokenCache>>, String);

/// 从上游原始 SSE 提取真实输入用量，不把转换后的占位值写回缓存。
pub(crate) fn tap_input_tokens<S>(
    stream: S,
    protocol: ccextra_core::route::Protocol,
    scope: Option<TokenCacheScope>,
) -> impl futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send
where
    S: futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send,
{
    use ccextra_core::route::Protocol;
    use futures::StreamExt;
    // Claude 与官方透传不提取 input tokens(下方 match 恒 None),整体跳过解析;
    // scope 缺失同样零成本透传。
    let active =
        scope.is_some() && !matches!(protocol, Protocol::Claude | Protocol::AnthropicOfficial);
    // 预过滤关键词按协议选:Gemini 的 usageMetadata 无小写 "usage" 子串,
    // 其取值路径均含 promptTokenCount。
    let usage_keyword = match protocol {
        Protocol::Gemini => "promptTokenCount",
        Protocol::Claude
        | Protocol::AnthropicOfficial
        | Protocol::OpenAiChat
        | Protocol::OpenAiResponses => "usage",
    };
    let mut parser = crate::sse::parser::SseParser::new();
    async_stream::stream! {
        futures::pin_mut!(stream);
        loop {
            let chunk = stream.next().await;
            if active
                && let Some((cache, session)) = scope.as_ref() {
                    let events = match &chunk {
                        Some(Ok(bytes)) => parser.push(bytes),
                        None => parser.finish(),
                        Some(Err(_)) => Vec::new(),
                    };
                    for event in events {
                        // 子串预过滤:usage 只出现在少数帧,免每事件全量 JSON 解析
                        if !event.data.contains(usage_keyword) {
                            continue;
                        }
                        let Ok(value) = serde_json::from_str::<serde_json::Value>(&event.data) else {
                            continue;
                        };
                        let tokens = match protocol {
                            Protocol::OpenAiChat => value
                                .pointer("/usage/prompt_tokens")
                                .or_else(|| value.pointer("/choices/0/usage/prompt_tokens"))
                                .and_then(serde_json::Value::as_u64)
                                .and_then(|tokens| usize::try_from(tokens).ok())
                                .filter(|tokens| *tokens > 0),
                            Protocol::OpenAiResponses => extract_responses_input_tokens(&value),
                            Protocol::Gemini => value
                                .pointer("/usageMetadata/promptTokenCount")
                                .and_then(serde_json::Value::as_u64)
                                .and_then(|tokens| usize::try_from(tokens).ok())
                                .filter(|tokens| *tokens > 0),
                            Protocol::Claude | Protocol::AnthropicOfficial => None,
                        };
                        if let Some(tokens) = tokens
                            && let Ok(mut cache) = cache.lock() {
                                cache.insert(session.clone(), tokens);
                            }
                    }
                }
            match chunk {
                Some(chunk) => yield chunk,
                None => break,
            }
        }
    }
}

pub(crate) type DriftUsageScope = (
    ccextra_core::cache_stabilization::DriftState,
    String, // stable parent bucket
);

/// 旁路观测上游 cache_read / cache_creation，关联 drift pending。
/// `scope == None` 时零成本透传（不解析）；仅在父级 WARN 写过 pending 时接线。
/// 不改写 `tap_input_tokens`。
pub(crate) fn tap_drift_cache_usage<S>(
    stream: S,
    protocol: ccextra_core::route::Protocol,
    scope: Option<DriftUsageScope>,
) -> impl futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send
where
    S: futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send,
{
    use ccextra_core::cache_stabilization::observe_cache_usage;
    use futures::StreamExt;
    let mut parser = crate::sse::parser::SseParser::new();
    let mut done = false;
    async_stream::stream! {
        futures::pin_mut!(stream);
        loop {
            let chunk = stream.next().await;
            if !done
                && let Some((drift, parent)) = scope.as_ref() {
                    let events = match &chunk {
                        Some(Ok(bytes)) => parser.push(bytes),
                        None => parser.finish(),
                        Some(Err(_)) => Vec::new(),
                    };
                    for event in events {
                        // 子串预过滤:各协议 cache usage 均在 usage 对象内,免每事件全量解析
                        if !event.data.contains("usage") {
                            continue;
                        }
                        let Ok(value) = serde_json::from_str::<serde_json::Value>(&event.data) else {
                            continue;
                        };
                        if let Some((cache_read, cache_creation)) =
                            extract_cache_usage_tokens(protocol, &value)
                        {
                            observe_cache_usage(drift, parent, cache_read, cache_creation);
                            done = true;
                            break;
                        }
                    }
                }
            match chunk {
                Some(chunk) => yield chunk,
                None => break,
            }
        }
    }
}

fn extract_cache_usage_tokens(
    protocol: ccextra_core::route::Protocol,
    value: &serde_json::Value,
) -> Option<(i64, i64)> {
    use ccextra_core::route::Protocol;
    match protocol {
        Protocol::Claude => {
            // Anthropic SSE: message_delta / message_start 带 usage
            let usage = value
                .pointer("/usage")
                .or_else(|| value.pointer("/message/usage"))?;
            let cache_read = usage
                .get("cache_read_input_tokens")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let cache_creation = usage
                .get("cache_creation_input_tokens")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            // 至少见到一个 cache 字段才关联，避免无 usage 的中间帧
            if usage.get("cache_read_input_tokens").is_none()
                && usage.get("cache_creation_input_tokens").is_none()
            {
                return None;
            }
            Some((cache_read, cache_creation))
        }
        Protocol::OpenAiChat => {
            let usage = value.get("usage")?;
            let cache_read = usage
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let cache_creation = usage
                .pointer("/prompt_tokens_details/cache_write_tokens")
                .or_else(|| usage.pointer("/prompt_tokens_details/cache_creation_tokens"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            // Chat 流尾才有 usage；有 usage 对象即关联
            Some((cache_read, cache_creation))
        }
        Protocol::OpenAiResponses => extract_responses_cache_usage(value),
        Protocol::Gemini => None,
        Protocol::AnthropicOfficial => {
            tracing::error!("AnthropicOfficial 不应进入 extract_cache_usage_tokens");
            None
        }
    }
}

pub(crate) fn extract_responses_input_tokens(value: &serde_json::Value) -> Option<usize> {
    value
        .pointer("/response/usage/input_tokens")
        .and_then(serde_json::Value::as_u64)
        .and_then(|tokens| usize::try_from(tokens).ok())
        .filter(|tokens| *tokens > 0)
}

/// 从已解析的 Responses SSE 事件 JSON 记录真实 input tokens(供单次解析 SSE 路径复用)。
pub(crate) fn record_responses_input_tokens(scope: &TokenCacheScope, value: &serde_json::Value) {
    if let Some(tokens) = extract_responses_input_tokens(value)
        && let Ok(mut cache) = scope.0.lock()
    {
        cache.insert(scope.1.clone(), tokens);
    }
}

/// 从已解析的 Responses SSE 事件 JSON 提取 cache usage(供单次解析 SSE 路径复用)。
pub(crate) fn extract_responses_cache_usage(value: &serde_json::Value) -> Option<(i64, i64)> {
    let usage = value
        .pointer("/response/usage")
        .or_else(|| value.get("usage"))?;
    let cache_read = usage
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let cache_creation = usage
        .pointer("/input_tokens_details/cache_write_tokens")
        .or_else(|| usage.pointer("/input_tokens_details/cache_creation_tokens"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    Some((cache_read, cache_creation))
}

pub struct SessionTokenCache {
    entries: HashMap<String, Entry>,
    next_sequence: u64,
}

impl SessionTokenCache {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
            next_sequence: 0,
        }
    }

    pub(crate) fn insert(&mut self, session: impl Into<String>, tokens: usize) {
        self.insert_at(session, tokens, Instant::now());
    }

    fn insert_at(&mut self, session: impl Into<String>, tokens: usize, written_at: Instant) {
        let session = session.into();
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        self.entries.insert(session, (tokens, written_at, sequence));
        if self.entries.len() > CAPACITY
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, _, sequence))| *sequence)
                .map(|(session, _)| session.clone())
        {
            self.entries.remove(&oldest);
        }
    }

    pub(crate) fn get(&mut self, session: &str) -> Option<usize> {
        let (tokens, written_at, _) = self.entries.get(session).copied()?;
        if written_at.elapsed() >= TTL {
            self.entries.remove(session);
            return None;
        }
        Some(tokens)
    }
}

impl Default for SessionTokenCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_and_reads_tokens() {
        let mut cache = SessionTokenCache::new();
        cache.insert("session", 42);
        assert_eq!(cache.get("session"), Some(42));
    }

    #[test]
    fn expired_entry_is_missing_without_refresh_on_read() {
        let mut cache = SessionTokenCache::new();
        cache.insert_at("session", 42, Instant::now() - TTL - Duration::from_secs(1));
        assert_eq!(cache.get("session"), None);
    }

    #[test]
    fn evicts_oldest_entry_at_capacity() {
        let mut cache = SessionTokenCache::new();
        for index in 0..CAPACITY {
            cache.insert_at(index.to_string(), index, Instant::now());
        }
        cache.insert_at("new", 999, Instant::now() + Duration::from_secs(1));
        assert_eq!(cache.get("0"), None);
        assert_eq!(cache.get("new"), Some(999));
    }

    #[test]
    fn updating_session_replaces_value_and_refreshes_write_time() {
        let mut cache = SessionTokenCache::new();
        cache.insert_at("session", 1, Instant::now() - TTL + Duration::from_secs(1));
        cache.insert("session", 2);
        assert_eq!(cache.get("session"), Some(2));
    }

    fn scope() -> TokenCacheScope {
        (
            std::sync::Arc::new(std::sync::Mutex::new(SessionTokenCache::new())),
            "s".to_string(),
        )
    }

    /// 驱动 tap 流到 EOF,返回透传字节(必须与输入逐帧一致)
    async fn drain_tap(
        protocol: ccextra_core::route::Protocol,
        scope: Option<TokenCacheScope>,
        frames: Vec<String>,
    ) -> Vec<bytes::Bytes> {
        use futures::StreamExt;
        let input: Vec<bytes::Bytes> = frames.into_iter().map(bytes::Bytes::from).collect();
        let expected = input.clone();
        let stream = futures::stream::iter(input.into_iter().map(Ok));
        let tapped = tap_input_tokens(stream, protocol, scope);
        futures::pin_mut!(tapped);
        let mut out = Vec::new();
        while let Some(chunk) = tapped.next().await {
            out.push(chunk.unwrap());
        }
        assert_eq!(out, expected);
        out
    }

    #[tokio::test]
    async fn tap_extracts_openai_chat_usage_and_passes_frames_through() {
        let scope = scope();
        let frames = vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".to_string(),
            "data: {\"usage\":{\"prompt_tokens\":77}}\n\n".to_string(),
        ];
        drain_tap(
            ccextra_core::route::Protocol::OpenAiChat,
            Some(scope.clone()),
            frames,
        )
        .await;
        assert_eq!(scope.0.lock().unwrap().get("s"), Some(77));
    }

    #[tokio::test]
    async fn tap_skips_claude_protocol_entirely() {
        let scope = scope();
        let frames = vec!["data: {\"usage\":{\"input_tokens\":77}}\n\n".to_string()];
        drain_tap(
            ccextra_core::route::Protocol::Claude,
            Some(scope.clone()),
            frames,
        )
        .await;
        assert_eq!(scope.0.lock().unwrap().get("s"), None);
    }

    #[tokio::test]
    async fn tap_gemini_usage_survives_substring_prefilter() {
        let scope = scope();
        let frames = vec![
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}]}\n\n"
                .to_string(),
            "data: {\"usageMetadata\":{\"promptTokenCount\":9}}\n\n".to_string(),
        ];
        drain_tap(
            ccextra_core::route::Protocol::Gemini,
            Some(scope.clone()),
            frames,
        )
        .await;
        assert_eq!(scope.0.lock().unwrap().get("s"), Some(9));
    }

    #[tokio::test]
    async fn tap_ignores_malformed_usage_frame_and_keeps_later_one() {
        let scope = scope();
        let frames = vec![
            "data: {\"usage\": broken json\n\n".to_string(),
            "data: {\"usage\":{\"prompt_tokens\":5}}\n\n".to_string(),
        ];
        drain_tap(
            ccextra_core::route::Protocol::OpenAiChat,
            Some(scope.clone()),
            frames,
        )
        .await;
        assert_eq!(scope.0.lock().unwrap().get("s"), Some(5));
    }
}
