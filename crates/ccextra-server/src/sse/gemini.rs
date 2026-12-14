// Gemini SSE 流 → Anthropic SSE 转换

use super::SseStreamPin;
use super::emit;
use super::parser::{SseEvent, SseParser};
use bytes::{BufMut, Bytes, BytesMut};
use ccextra_core::convert::{
    GeminiStreamState, convert_gemini_stream_chunk, finalize_gemini_stream,
    force_finalize_gemini_stream,
};
use futures::Stream;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Default)]
struct GeminiRelayState {
    stream: GeminiStreamState,
    message_started: bool,
    finished: bool,
    upstream_failed: bool,
    saw_payload: bool,
}

fn finish_gemini_relay(relay: &mut GeminiRelayState) -> Vec<Bytes> {
    let mut output = Vec::new();
    if !relay.saw_payload || !relay.message_started {
        output.push(emit::timeout_error_event(
            "upstream stream ended before response start",
        ));
        relay.upstream_failed = true;
        relay.finished = true;
        return output;
    }

    // MALFORMED api_error 已下发:不再补 message_stop(对齐 CPA 7f2f17d7)
    if relay.stream.api_error_emitted {
        relay.upstream_failed = true;
        relay.finished = true;
        return output;
    }

    // 未完成终态收尾(缺 finishReason 或有 finishReason 但缺 usageMetadata)时强制关块并补终态,
    // 确保 tool_use 开放 JSON 闭合 `}`、延迟签名刷出及 message_delta 完整。
    for event in force_finalize_gemini_stream(&mut relay.stream) {
        let event_type = event["type"].as_str().unwrap_or("");
        output.push(emit::sse(event_type, &event));
    }
    if relay.stream.api_error_emitted {
        relay.upstream_failed = true;
        relay.finished = true;
        return output;
    }
    output.push(emit::message_stop());
    relay.finished = true;
    output
}

/// google.rpc 错误对象至少有一个非空字段(忽略 proto3 OK 的 `code: 0`)
/// (对齐 CPA HasNonEmptyGoogleRPCErrorFields)
fn has_non_empty_rpc_error_fields(error: &serde_json::Map<String, serde_json::Value>) -> bool {
    error.iter().any(|(key, value)| match value {
        serde_json::Value::Null => false,
        serde_json::Value::Number(number) => !(key == "code" && number.as_i64() == Some(0)),
        serde_json::Value::String(text) => !text.trim().is_empty(),
        serde_json::Value::Bool(_) | serde_json::Value::Object(_) => true,
        serde_json::Value::Array(items) => !items.is_empty(),
    })
}

/// 数组元素是否带错误(对齐 CPA hasGoogleRPCErrorField:`error` 为对象时只看其字段,
/// 不再回看 `response.error`)
fn has_google_rpc_error_field(item: &serde_json::Value) -> bool {
    match item.get("error") {
        Some(serde_json::Value::Object(error)) => return has_non_empty_rpc_error_fields(error),
        Some(serde_json::Value::String(text)) if !text.trim().is_empty() => return true,
        _ => {}
    }
    item.pointer("/response/error")
        .and_then(serde_json::Value::as_object)
        .is_some_and(has_non_empty_rpc_error_fields)
}

/// RPC 数组帧(`[{"error":{...}}]` / `[{"candidates":[]},{"error":{...}}]`)解包:取首个带
/// error/response.error 的对象元素,否则取首元素对象;非数组原样返回
/// (对齐 CPA UnwrapGoogleRPCErrorObjectBytes)
fn unwrap_google_rpc_error_array(value: serde_json::Value) -> serde_json::Value {
    let serde_json::Value::Array(items) = value else {
        return value;
    };
    let matched = items
        .iter()
        .position(|item| item.is_object() && has_google_rpc_error_field(item));
    match matched {
        Some(index) => items.into_iter().nth(index).unwrap_or_default(),
        None => match items.into_iter().next() {
            Some(first) if first.is_object() => first,
            _ => serde_json::Value::Null,
        },
    }
}

/// 正整数(数字或纯数字字符串);浮点、科学计数、布尔不算(对齐 CPA parseGeminiInBandErrorInt)
fn parse_in_band_error_int(value: Option<&serde_json::Value>) -> Option<i64> {
    let parsed = match value? {
        serde_json::Value::Number(number) => number.as_i64()?,
        serde_json::Value::String(text) => {
            let raw = text.trim();
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            raw.parse::<i64>().ok()?
        }
        _ => return None,
    };
    (parsed > 0).then_some(parsed)
}

/// google.rpc code/status → HTTP;4xx/5xx 原样,其余按 gRPC 映射,未识别 502
/// (对齐 CPA MapGoogleRPCStatusToHTTP)
fn map_google_rpc_status_to_http(code: i64, status: &str) -> u16 {
    if (400..=599).contains(&code) {
        return code as u16;
    }
    match code {
        1 => return 499,
        2 | 13 | 15 => return 500,
        3 | 9 | 11 => return 400,
        4 => return 504,
        5 => return 404,
        6 | 10 => return 409,
        7 => return 403,
        8 => return 429,
        12 => return 501,
        14 => return 503,
        16 => return 401,
        _ => {}
    }
    match status.trim().to_ascii_uppercase().as_str() {
        "CANCELLED" => 499,
        "INVALID_ARGUMENT" | "FAILED_PRECONDITION" | "OUT_OF_RANGE" => 400,
        "UNAUTHENTICATED" => 401,
        "PERMISSION_DENIED" => 403,
        "NOT_FOUND" => 404,
        "ALREADY_EXISTS" | "ABORTED" => 409,
        "RESOURCE_EXHAUSTED" => 429,
        "UNKNOWN" | "INTERNAL" | "DATA_LOSS" => 500,
        "UNIMPLEMENTED" => 501,
        "UNAVAILABLE" => 503,
        "DEADLINE_EXCEEDED" => 504,
        _ => 502,
    }
}

/// 流内错误帧识别(对齐 CPA 44c9b4e06 geminiInBandError):Gemini 直连带非空 candidates
/// 不算错误;Antigravity 不豁免(CPA AG 执行器 extractAntigravityInBandError 只看
/// error / response.error,不看 candidates,也与本函数此前对 AG 的行为一致)。
/// 取 error / response.error(对象或非空字符串);code 缺失或不在 400..=599 时回退
/// status_code,再经 gRPC code/status 映射。返回 (HTTP 状态, 归一化 `{"error":...}` body)
fn gemini_in_band_error(chunk: &serde_json::Value, antigravity: bool) -> Option<(u16, Vec<u8>)> {
    let has_candidates = |path: &str| {
        chunk
            .pointer(path)
            .and_then(serde_json::Value::as_array)
            .is_some_and(|c| !c.is_empty())
    };
    if !antigravity && (has_candidates("/candidates") || has_candidates("/response/candidates")) {
        return None;
    }
    let error = [chunk.get("error"), chunk.pointer("/response/error")]
        .into_iter()
        .flatten()
        .find(|e| e.is_object() || e.as_str().is_some_and(|text| !text.trim().is_empty()))?;
    let mut code = parse_in_band_error_int(error.get("code"));
    match code {
        None => code = parse_in_band_error_int(error.get("status_code")),
        Some(c) if !(400..=599).contains(&c) => {
            if let Some(sc) = parse_in_band_error_int(error.get("status_code"))
                .filter(|sc| (400..=599).contains(sc))
            {
                code = Some(sc);
            }
        }
        Some(_) => {}
    }
    let status = error.get("status").and_then(|s| s.as_str()).unwrap_or("");
    let http_status = map_google_rpc_status_to_http(code.unwrap_or(0), status);
    // 字符串 error 包成 {"message":...},response.error 提到根,便于提取上游文案;网关封装帧
    // 的顶层 request_id 保留(与 HTTP 错误路径 anthropic_error_value 一致)
    let mut normalized = match error {
        serde_json::Value::String(text) => serde_json::json!({"error": {"message": text}}),
        _ => serde_json::json!({"error": error}),
    };
    if let Some(request_id) = chunk.get("request_id").filter(|id| id.is_string()) {
        normalized["request_id"] = request_id.clone();
    }
    Some((
        http_status,
        serde_json::to_vec(&normalized).unwrap_or_default(),
    ))
}

/// AG replay 账本旁路(AgStreamReplayExtractor)复用:与 relay 同口径判定 AG 流内错误帧
/// (RPC 数组先解包,error / response.error,Antigravity 不因 candidates 豁免)
pub(crate) fn is_antigravity_in_band_error_frame(frame: &serde_json::Value) -> bool {
    if frame.is_array() {
        gemini_in_band_error(&unwrap_google_rpc_error_array(frame.clone()), true).is_some()
    } else {
        gemini_in_band_error(frame, true).is_some()
    }
}

fn process_gemini_events(
    events: Vec<SseEvent>,
    relay: &mut GeminiRelayState,
    input_tokens: i64,
    tool_map: &HashMap<String, String>,
    signature_model: Option<&str>,
    original_request: Option<&serde_json::Value>,
) -> Vec<Bytes> {
    let mut output = Vec::new();
    for event in events {
        if relay.finished {
            continue;
        }
        if event.event.as_deref() == Some("error") {
            // 上游错误事件直接转发。
            let mut buf = BytesMut::new();
            buf.put(b"event: error\ndata: " as &[u8]);
            buf.put(event.data.as_bytes());
            buf.put(b"\n\n" as &[u8]);
            output.push(buf.freeze());
            relay.upstream_failed = true;
            relay.finished = true;
            continue;
        }

        if event.data.trim() == "[DONE]" {
            output.extend(finish_gemini_relay(relay));
            continue;
        }

        let chunk: serde_json::Value = match serde_json::from_str(&event.data) {
            // RPC 数组包装帧先解包(对齐 CPA normalizeGeminiSSEFrame / UnwrapGoogleRPCErrorObjectBytes)
            Ok(value) => unwrap_google_rpc_error_array(value),
            Err(error) => {
                tracing::warn!("Gemini SSE 解析失败: {} data={}", error, event.data);
                continue;
            }
        };

        // 无 `event: error` 的流内错误帧:转 Anthropic error 收尾,不再按正常结束
        // (对齐 CPA 44c9b4e06 geminiInBandError;Antigravity 同经 MapGoogleRPCStatusToHTTP)
        if let Some((code, error_body)) = gemini_in_band_error(&chunk, signature_model.is_some()) {
            let status = axum::http::StatusCode::from_u16(code)
                .unwrap_or(axum::http::StatusCode::BAD_GATEWAY);
            // Google 输入 token 超限加 `prompt is too long: ` 前缀(对齐 CPA ff9339fe)
            let body = crate::http::error::to_google_anthropic_error(&error_body, status);
            let mut buf = BytesMut::new();
            buf.put(b"event: error\ndata: " as &[u8]);
            buf.put(body.as_slice());
            buf.put(b"\n\n" as &[u8]);
            output.push(buf.freeze());
            relay.upstream_failed = true;
            relay.finished = true;
            continue;
        }

        // Antigravity 信封解包;usageMetadata 可能在信封根或 cpaUsageMetadata。
        let mut chunk = match chunk.get("response") {
            Some(inner) => {
                let mut inner = inner.clone();
                if inner.get("usageMetadata").is_none()
                    && let Some(usage) = chunk
                        .get("usageMetadata")
                        .or_else(|| chunk.get("cpaUsageMetadata"))
                {
                    inner["usageMetadata"] = usage.clone();
                }
                inner
            }
            None => chunk,
        };
        if chunk.get("usageMetadata").is_none()
            && let Some(usage) = chunk.get("cpaUsageMetadata").cloned()
        {
            chunk["usageMetadata"] = usage;
        }

        // 空信封、空 candidates 不算已开始响应;usage 对象可单独作为有效 payload。
        let has_payload = chunk
            .get("candidates")
            .and_then(|c| c.as_array())
            .is_some_and(|candidates| !candidates.is_empty())
            || chunk
                .get("usageMetadata")
                .and_then(|u| u.as_object())
                .is_some_and(|usage| !usage.is_empty());
        if !has_payload {
            continue;
        }
        relay.saw_payload = true;

        // Gemini 流式响应格式与 OpenAI 类似,但字段名和结构不同:
        if !relay.message_started {
            // 缺失/空白 responseId 合成 msg_ id(对齐 CPA da4396fd)
            let msg_id = ccextra_core::convert::resolve_claude_message_id(
                chunk.get("responseId").and_then(|value| value.as_str()),
            );
            let model = chunk
                .get("modelVersion")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            output.push(emit::message_start(&msg_id, model, input_tokens, 0, true));
            relay.message_started = true;
        }

        for event in convert_gemini_stream_chunk(
            &chunk,
            &mut relay.stream,
            tool_map,
            signature_model,
            original_request,
        ) {
            let event_type = event["type"].as_str().unwrap_or("");
            output.push(emit::sse(event_type, &event));
        }
        for event in finalize_gemini_stream(&chunk, &mut relay.stream) {
            let event_type = event["type"].as_str().unwrap_or("");
            output.push(emit::sse(event_type, &event));
            // MALFORMED → api_error:流已开始则 SSE error 收尾,不补 message_stop
            if event_type == "error" || relay.stream.api_error_emitted {
                relay.upstream_failed = true;
                relay.finished = true;
            }
        }
    }
    output
}

/// Gemini SSE 流转 Anthropic SSE。
///
/// 未完成终态收尾(缺 finishReason 或 usage)时在 clean EOF/`[DONE]` 强制收尾(与 Antigravity 一致)。
/// 签名原样透传(CPA gemini/claude 响应侧不做归一化)。
pub fn relay_gemini_to_anthropic<S>(
    stream: S,
    estimated_input_tokens: Option<usize>,
    tool_names: Option<Arc<HashMap<String, String>>>,
    original_claude_request: Option<Arc<serde_json::Value>>,
) -> SseStreamPin
where
    S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    relay_gemini_like_to_anthropic(
        stream,
        estimated_input_tokens,
        tool_names,
        None,
        original_claude_request,
    )
}

/// Antigravity SSE 流转 Anthropic SSE。
///
/// 缺失 finishReason 或 usage 时按 CPA 在 clean EOF/`[DONE]` 强制收尾。
/// `signature_model` 为上游模型名,出站 thoughtSignature 按 CPA
/// formatClaudeSignatureValue 归一化(claude 组解回原生 E 形)。
pub fn relay_antigravity_to_anthropic<S>(
    stream: S,
    estimated_input_tokens: Option<usize>,
    tool_names: Option<Arc<HashMap<String, String>>>,
    signature_model: Arc<str>,
    original_claude_request: Option<Arc<serde_json::Value>>,
) -> SseStreamPin
where
    S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    relay_gemini_like_to_anthropic(
        stream,
        estimated_input_tokens,
        tool_names,
        Some(signature_model),
        original_claude_request,
    )
}

fn relay_gemini_like_to_anthropic<S>(
    stream: S,
    estimated_input_tokens: Option<usize>,
    tool_names: Option<Arc<HashMap<String, String>>>,
    signature_model: Option<Arc<str>>,
    original_claude_request: Option<Arc<serde_json::Value>>,
) -> SseStreamPin
where
    S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    let tool_map = tool_names.unwrap_or_default();
    let original_request = original_claude_request;

    Box::pin(async_stream::stream! {
        let mut parser = SseParser::new();
        let mut relay = GeminiRelayState::default();

        let input_tokens = estimated_input_tokens.unwrap_or(1);

        let mut stream = Box::pin(stream);
        loop {
            let chunk_bytes = match crate::sse::next_upstream_chunk(&mut stream).await {
                Ok(Some(Ok(bytes))) => bytes,
                Ok(Some(Err(e))) => {
                    // 终态后忽略 context cancellation(对齐 CPA dbc4aad9)
                    if relay.finished {
                        break;
                    }
                    let cause = crate::sse::error_chain(&e);
                    tracing::error!("Gemini 流读取错误: {}", cause);
                    yield Ok(emit::timeout_error_event(&format!("上游流中断: {cause}")));
                    relay.upstream_failed = true;
                    break;
                }
                Ok(None) => break,
                Err(msg) => {
                    // 终态后忽略解析错误
                    if relay.finished {
                        break;
                    }
                    yield Ok(emit::timeout_error_event(msg));
                    relay.upstream_failed = true;
                    break;
                }
            };
            for output in process_gemini_events(
                parser.push(&chunk_bytes),
                &mut relay,
                input_tokens as i64,
                &tool_map,
                signature_model.as_deref(),
                original_request.as_deref(),
            ) {
                yield Ok(output);
            }
            // 终态事件已完整下发后不再等上游 EOF(对齐 sub2api 277aa1411:
            // finished 后事件本就被忽略,提前结束无语义差异)
            if relay.finished {
                break;
            }
        }

        // flush 没有末尾空行的 SSE 事件。
        if !relay.finished && !relay.upstream_failed {
            for output in process_gemini_events(
                parser.finish(),
                &mut relay,
                input_tokens as i64,
                &tool_map,
                signature_model.as_deref(),
                original_request.as_deref(),
            ) {
                yield Ok(output);
            }
        }

        // clean EOF 可收尾;read error 或空流不得伪造成功完成。
        if !relay.finished && !relay.upstream_failed {
            for output in finish_gemini_relay(&mut relay) {
                yield Ok(output);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use futures::stream;

    async fn collect_output<S>(stream: S) -> String
    where
        S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    {
        relay_gemini_to_anthropic(stream, None, None, None)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|item| String::from_utf8_lossy(&item.unwrap()).into_owned())
            .collect()
    }

    async fn collect_antigravity_output<S>(stream: S) -> String
    where
        S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    {
        relay_antigravity_to_anthropic(stream, None, None, Arc::from("gemini-2.5-pro"), None)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|item| String::from_utf8_lossy(&item.unwrap()).into_owned())
            .collect()
    }

    #[tokio::test]
    async fn test_empty_gemini_response_is_error() {
        let output = collect_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"response\":{}}\n\ndata: [DONE]\n\n",
        ))]))
        .await;
        assert!(output.contains("event: error"));
        assert!(!output.contains("event: message_start"));
        assert!(!output.contains("event: message_stop"));
    }

    #[tokio::test]
    async fn test_gemini_done_without_finish_synthesizes_terminal() {
        let output = collect_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]} }],\"usageMetadata\":{\"promptTokenCount\":3}}\n\ndata: [DONE]\n\n",
        ))]))
        .await;
        assert_eq!(output.matches("event: message_delta").count(), 1);
        assert_eq!(output.matches("event: message_stop").count(), 1);
    }

    #[tokio::test]
    async fn test_antigravity_done_without_finish_synthesizes_terminal() {
        let output = collect_antigravity_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}],\"usageMetadata\":{\"promptTokenCount\":3}}}\n\ndata: [DONE]\n\n",
        ))]))
        .await;
        assert_eq!(output.matches("event: message_delta").count(), 1);
        assert_eq!(output.matches("event: message_stop").count(), 1);
    }

    #[tokio::test]
    async fn test_antigravity_done_with_finish_without_usage_force_finalizes() {
        let output = collect_antigravity_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]},\"finishReason\":\"STOP\"}]}}\n\ndata: [DONE]\n\n",
        ))]))
        .await;
        assert_eq!(output.matches("event: content_block_stop").count(), 1);
        assert_eq!(output.matches("event: message_delta").count(), 1);
        assert_eq!(output.matches("event: message_stop").count(), 1);
    }

    #[tokio::test]
    async fn test_antigravity_tool_continuation_finish_without_usage_closes_json_and_signature() {
        let sig = "sig_tool_continuation_without_usage";
        let output = collect_antigravity_output(stream::iter(vec![Ok(Bytes::from(format!(
            "data: {{\"response\":{{\"candidates\":[{{\"content\":{{\"parts\":[{{\"functionCall\":{{\"name\":\"read_file\",\"args\":{{\"path\":\"a.go\"}}}}}}]}}}}]}}}} \n\n\
             data: {{\"response\":{{\"candidates\":[{{\"content\":{{\"parts\":[{{\"thoughtSignature\":\"{sig}\",\"functionCall\":{{\"args\":{{\"line\":1}}}}}}]}},\"finishReason\":\"STOP\"}}]}}}}\n\n\
             data: [DONE]\n\n"
        )))]))
        .await;
        let partials: String = output
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .filter(|v| {
                v["type"] == "content_block_delta" && v["delta"]["type"] == "input_json_delta"
            })
            .filter_map(|v| v["delta"]["partial_json"].as_str().map(str::to_string))
            .collect();
        let parsed: serde_json::Value =
            serde_json::from_str(&partials).expect("open tool_use JSON must be closed with `}`");
        assert_eq!(parsed, serde_json::json!({"path": "a.go", "line": 1}));
        assert!(
            output.contains(sig),
            "deferred thoughtSignature missing: {output}"
        );
        assert_eq!(
            output.matches("event: message_delta").count(),
            1,
            "{output}"
        );
        assert!(output.contains("\"stop_reason\":\"tool_use\""), "{output}");
        assert_eq!(output.matches("event: message_stop").count(), 1, "{output}");
    }

    #[tokio::test]
    async fn test_gemini_tool_without_finish_or_usage_closes_json() {
        let output = collect_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"read_file\",\"args\":{\"path\":\"a.go\"}}}]}}]}\n\ndata: [DONE]\n\n",
        ))]))
        .await;
        let partials: String = output
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .filter(|v| {
                v["type"] == "content_block_delta" && v["delta"]["type"] == "input_json_delta"
            })
            .filter_map(|v| v["delta"]["partial_json"].as_str().map(str::to_string))
            .collect();
        let parsed: serde_json::Value = serde_json::from_str(&partials)
            .expect("Gemini direct tool_use JSON must close with `}`");
        assert_eq!(parsed, serde_json::json!({"path": "a.go"}));
        assert_eq!(
            output.matches("event: content_block_stop").count(),
            1,
            "{output}"
        );
        assert_eq!(
            output.matches("event: message_delta").count(),
            1,
            "{output}"
        );
        assert_eq!(output.matches("event: message_stop").count(), 1, "{output}");
    }

    /// 对齐 CPA da4396fd:流式 message_start 在 responseId 缺失/空白时合成 msg_ id,非空则去空白沿用
    #[tokio::test]
    async fn test_message_start_id_fallback_and_trim() {
        let start_id = |output: &str| -> String {
            let line = output
                .lines()
                .find(|l| l.starts_with("data: ") && l.contains("\"message_start\""))
                .unwrap()
                .to_string();
            let v: serde_json::Value = serde_json::from_str(&line["data: ".len()..]).unwrap();
            v["message"]["id"].as_str().unwrap().to_string()
        };
        let mut ids = Vec::new();
        for rid in ["", ",\"responseId\":\"\"", ",\"responseId\":\"  \""] {
            let frame = format!(
                "data: {{\"response\":{{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":[{{\"text\":\"hi\"}}]}},\"finishReason\":\"STOP\"}}]{rid}}}}}\n\n"
            );
            let output =
                collect_antigravity_output(stream::iter(vec![Ok(Bytes::from(frame))])).await;
            let id = start_id(&output);
            assert!(id.starts_with("msg_") && id.len() > 4, "{output}");
            ids.push(id);
        }
        ids.dedup();
        assert_eq!(ids.len(), 3, "{ids:?}");

        let output = collect_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"responseId\":\"  resp_1  \",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]},\"finishReason\":\"STOP\"}]}\n\n",
        ))]))
        .await;
        assert_eq!(start_id(&output), "resp_1");
    }

    #[tokio::test]
    async fn test_clean_eof_with_payload_is_finalized() {
        let output = collect_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}]}\n\n",
        ))]))
        .await;
        assert!(output.contains("event: message_start"));
        assert!(output.contains("event: message_stop"));
        assert!(!output.contains("event: error"));
    }

    #[tokio::test]
    async fn test_finish_flushes_payload_without_trailing_blank_line() {
        let output = collect_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}]}\n",
        ))]))
        .await;
        assert!(output.contains("event: message_start"));
        assert!(output.contains("event: message_stop"));
        assert!(!output.contains("event: error"));
    }

    #[tokio::test]
    async fn test_finish_flushes_done_without_trailing_blank_line() {
        let output = collect_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}]}\n\ndata: [DONE]\n",
        ))]))
        .await;
        assert_eq!(output.matches("event: message_stop").count(), 1);
        assert!(!output.contains("event: error"));
    }

    #[tokio::test]
    async fn test_usage_only_payload_is_finalized() {
        let output = collect_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"usageMetadata\":{\"promptTokenCount\":3}}\n\n",
        ))]))
        .await;
        assert!(output.contains("event: message_start"));
        assert!(output.contains("event: message_stop"));
        assert!(!output.contains("event: error"));
    }
    #[tokio::test]
    async fn test_read_error_does_not_finalize_successfully() {
        let output = collect_output(stream::iter(vec![
            Ok(Bytes::from(
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}]}\n\n",
            )),
            Err(std::io::Error::other("upstream read failed")),
        ]))
        .await;
        assert!(output.contains("event: error"));
        assert!(!output.contains("event: message_stop"));
    }

    #[tokio::test]
    async fn test_malformed_function_call_emits_sse_api_error() {
        // 对齐 CPA 7f2f17d7:流式 MALFORMED 无 tool_call → event:error api_error,无 message_stop
        let output = collect_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[]},\"finishReason\":\"MALFORMED_FUNCTION_CALL\"}],\"modelVersion\":\"m\"}\n\ndata: [DONE]\n\n",
        ))]))
        .await;
        assert!(output.contains("event: error"), "{output}");
        assert!(output.contains("\"type\":\"api_error\""), "{output}");
        assert!(output.contains("MALFORMED_FUNCTION_CALL"), "{output}");
        assert!(!output.contains("event: message_stop"), "{output}");
        assert!(!output.contains("\"stop_reason\":\"refusal\""), "{output}");
        assert_eq!(
            output.matches("event: message_delta").count(),
            0,
            "{output}"
        );
    }

    #[tokio::test]
    async fn test_unexpected_tool_call_emits_sse_api_error() {
        // 对齐 CPA cf07c78a:零输出 UNEXPECTED_TOOL_CALL 同 MALFORMED 走 api_error
        let output = collect_antigravity_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[]},\"finishReason\":\"UNEXPECTED_TOOL_CALL\"}],\"modelVersion\":\"m\"}}\n\ndata: [DONE]\n\n",
        ))]))
        .await;
        assert!(output.contains("event: error"), "{output}");
        assert!(output.contains("UNEXPECTED_TOOL_CALL"), "{output}");
        assert!(!output.contains("event: message_stop"), "{output}");
        assert!(!output.contains("\"stop_reason\":\"end_turn\""), "{output}");
    }

    #[tokio::test]
    async fn test_data_error_frame_before_start_emits_upstream_message() {
        // 无 event: error 的 data 错误帧:保留上游原因与状态映射,不再报 "ended before response start"
        let output = collect_antigravity_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"error\":{\"code\":429,\"message\":\"Resource has been exhausted\",\"status\":\"RESOURCE_EXHAUSTED\"}}\n\n",
        ))]))
        .await;
        assert!(output.starts_with("event: error\n"), "{output}");
        assert!(output.contains("\"type\":\"rate_limit_error\""), "{output}");
        assert!(output.contains("Resource has been exhausted"), "{output}");
        assert!(!output.contains("ended before response start"), "{output}");
        assert!(!output.contains("event: message_start"), "{output}");
        assert_eq!(output.matches("event: error").count(), 1, "{output}");
    }

    #[tokio::test]
    async fn test_data_error_frame_input_token_exceeded_gets_prompt_too_long() {
        // 对齐 CPA ff9339fe:已提交流内的 400 输入 token 超限同样加前缀
        let output = collect_antigravity_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"error\":{\"code\":400,\"message\":\"The input token count exceeds the maximum number of tokens allowed (1048576).\",\"status\":\"INVALID_ARGUMENT\"}}\n\n",
        ))]))
        .await;
        assert!(
            output.contains("\"type\":\"invalid_request_error\""),
            "{output}"
        );
        assert!(
            output.contains("\"message\":\"prompt is too long: The input token count exceeds"),
            "{output}"
        );
    }

    #[tokio::test]
    async fn test_data_error_frame_after_content_stops_without_message_stop() {
        // 对齐 CPA stream.go:流中错误帧终止流;不得补 end_turn / message_stop 伪装完整
        let output = collect_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hi\"}]}}]}\n\ndata: {\"error\":{\"code\":503,\"message\":\"The model is overloaded.\",\"status\":\"UNAVAILABLE\"}}\n\ndata: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"late\"}]},\"finishReason\":\"STOP\"}]}\n\n",
        ))]))
        .await;
        assert!(output.contains("event: message_start"), "{output}");
        assert!(output.contains("event: error"), "{output}");
        assert!(output.contains("\"type\":\"api_error\""), "{output}");
        assert!(output.contains("The model is overloaded."), "{output}");
        assert!(!output.contains("late"), "{output}");
        assert!(!output.contains("event: message_stop"), "{output}");
        assert!(!output.contains("\"stop_reason\":\"end_turn\""), "{output}");
    }

    #[tokio::test]
    async fn test_data_error_frame_invalid_code_maps_502() {
        let output = collect_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"error\":{\"code\":200,\"message\":\"weird\"}}\n\n",
        ))]))
        .await;
        assert!(output.contains("\"type\":\"api_error\""), "{output}");
        assert!(output.contains("weird"), "{output}");
    }

    #[test]
    fn test_gemini_in_band_error_edge_cases() {
        // 对齐 CPA 44c9b4e06 TestGeminiInBandErrorEdgeCases
        let cases: &[(&str, Option<u16>)] = &[
            (r#"{"error":null}"#, None),
            (r#"{"error":false}"#, None),
            (r#"{"error":"   "}"#, None),
            (
                r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]}}],"error":{"code":503}}"#,
                None,
            ),
            (
                r#"{"response":{"candidates":[{"content":{"parts":[{"text":"hi"}]}}],"error":{"code":503}}}"#,
                None,
            ),
            (
                r#"{"candidates":[],"error":{"code":503,"message":"overload"}}"#,
                Some(503),
            ),
            (r#"{"error":"upstream overloaded"}"#, Some(502)),
            (r#"{"error":{}}"#, Some(502)),
            (
                r#"{"error":{"status":"RESOURCE_EXHAUSTED","message":"rate limited"}}"#,
                Some(429),
            ),
            (
                r#"{"error":{"code":200,"status_code":503,"message":"proxy 503"}}"#,
                Some(503),
            ),
            (
                r#"{"response":{"error":{"code":400,"message":"bad request"}}}"#,
                Some(400),
            ),
            (r#"{"error":{"code":true}}"#, Some(502)),
            (
                r#"{"error":{"code":true,"status":"UNAVAILABLE"}}"#,
                Some(503),
            ),
            (r#"{"error":{"code":503.7}}"#, Some(502)),
            (r#"{"error":{"code":503.7,"status_code":503}}"#, Some(503)),
            (r#"{"error":{"code":503.0}}"#, Some(502)),
            (r#"{"error":{"code":5e2}}"#, Some(502)),
            (r#"{"error":{"status_code":true}}"#, Some(502)),
            (r#"{"error":{"code":true,"status":true}}"#, Some(502)),
            (
                r#"{"error":{"code":"503","message":"string code"}}"#,
                Some(503),
            ),
            (r#"{"error":{"code":14,"message":"grpc"}}"#, Some(503)),
            (r#"{"error":{"code":999,"message":"weird"}}"#, Some(502)),
        ];
        for (payload, want) in cases {
            let chunk: serde_json::Value = serde_json::from_str(payload).unwrap();
            let got = gemini_in_band_error(&chunk, false).map(|(code, _)| code);
            assert_eq!(got, *want, "{payload}");
        }
    }

    #[test]
    fn test_in_band_error_candidates_exemption_is_gemini_only() {
        // Gemini 直连:带非空 candidates 的帧不算错误(CPA geminiInBandError);
        // Antigravity:CPA extractAntigravityInBandError 不看 candidates,error 即错误
        let chunk = serde_json::json!({
            "candidates": [{"content": {"parts": [{"text": "hi"}]}}],
            "error": {"code": 503, "message": "overload"}
        });
        assert_eq!(gemini_in_band_error(&chunk, false), None);
        assert_eq!(
            gemini_in_band_error(&chunk, true).map(|(code, _)| code),
            Some(503)
        );
        let wrapped = serde_json::json!({
            "response": {"candidates": [{"content": {"parts": [{"text": "hi"}]}}], "error": {"code": 429}}
        });
        assert_eq!(gemini_in_band_error(&wrapped, false), None);
        assert_eq!(
            gemini_in_band_error(&wrapped, true).map(|(code, _)| code),
            Some(429)
        );
    }

    #[test]
    fn test_unwrap_google_rpc_error_array_selection() {
        // 对齐 CPA hasGoogleRPCErrorField:proto3 OK(code=0)错误对象不算带错误,取后面真正的错误元素
        let unwrapped = unwrap_google_rpc_error_array(serde_json::json!([
            {"error": {"code": 0}},
            {"error": {"code": 503, "message": "boom"}}
        ]));
        assert_eq!(unwrapped["error"]["code"], 503);
        // error 为对象时只看其字段,不回看 response.error:元素 0 的 response.error 有内容但
        // error={code:0} 判为无错误,必须跳过它选中元素 1 的真错误
        let unwrapped = unwrap_google_rpc_error_array(serde_json::json!([
            {"candidates": [], "error": {"code": 0}, "response": {"error": {"code": 500}}},
            {"error": {"code": 503, "message": "real"}}
        ]));
        assert_eq!(unwrapped["error"]["code"], 503);
        // 对齐 CPA hasGoogleRPCErrorField:response.error 只认对象,字符串型不算带错误,
        // 回落首元素(CPA UnwrapGoogleRPCErrorObjectBytes 同样回落,错误不上报)
        let unwrapped = unwrap_google_rpc_error_array(serde_json::json!([
            {"candidates": []},
            {"response": {"error": "upstream overloaded"}}
        ]));
        assert_eq!(unwrapped, serde_json::json!({"candidates": []}));
        assert_eq!(gemini_in_band_error(&unwrapped, true), None);
        // 首元素非对象且无错误元素 → Null(帧被忽略);非数组原样
        assert_eq!(
            unwrap_google_rpc_error_array(serde_json::json!([1, {"candidates": []}])),
            serde_json::Value::Null
        );
        assert_eq!(
            unwrap_google_rpc_error_array(serde_json::json!({"a": 1})),
            serde_json::json!({"a": 1})
        );
    }

    #[tokio::test]
    async fn test_data_error_frame_keeps_top_level_request_id() {
        // 网关封装帧的顶层 request_id 与 HTTP 错误路径一样保留(http/error.rs anthropic_error_value)
        for output in [
            collect_output(stream::iter(vec![Ok(Bytes::from(
                "data: {\"error\":{\"code\":503,\"message\":\"overloaded\"},\"request_id\":\"req_gw_1\"}\n\n",
            ))]))
            .await,
            collect_antigravity_output(stream::iter(vec![Ok(Bytes::from(
                "data: [{\"error\":\"upstream overloaded\",\"request_id\":\"req_gw_1\"}]\n\n",
            ))]))
            .await,
        ] {
            assert!(output.contains("event: error"), "{output}");
            assert!(output.contains("\"request_id\":\"req_gw_1\""), "{output}");
        }
    }

    #[tokio::test]
    async fn test_antigravity_continuation_finish_streams_max_tokens() {
        // CONTINUATION(未实现续写)按 CPA 续写耗尽的合成 MAX_TOKENS 语义收尾为 max_tokens
        let output = collect_antigravity_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"partial\"}]},\"finishReason\":\"CONTINUATION\"}],\"usageMetadata\":{\"promptTokenCount\":1,\"candidatesTokenCount\":1}}}\n\n",
        ))]))
        .await;
        assert!(output.contains("partial"), "{output}");
        assert!(
            output.contains("\"stop_reason\":\"max_tokens\""),
            "{output}"
        );
        assert!(output.contains("event: message_stop"), "{output}");
        assert!(!output.contains("event: error"), "{output}");
    }

    #[tokio::test]
    async fn test_antigravity_error_frame_with_candidates_is_error_but_gemini_is_not() {
        let frame = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hi\"}]}}],\"error\":{\"code\":503,\"message\":\"overloaded\"}}\n\n";
        let output = collect_antigravity_output(stream::iter(vec![Ok(Bytes::from(frame))])).await;
        assert!(output.contains("event: error"), "{output}");
        assert!(output.contains("overloaded"), "{output}");
        assert!(!output.contains("event: message_stop"), "{output}");
        let output = collect_output(stream::iter(vec![Ok(Bytes::from(frame))])).await;
        assert!(!output.contains("event: error"), "{output}");
    }

    #[tokio::test]
    async fn test_data_error_frame_wrapped_response_error_and_multiline() {
        // 对齐 CPA 44c9b4e06:response.error 包装 + 多行 data 帧同样识别,文案保留
        let output = collect_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"response\":{\"error\":{\ndata: \"code\":500,\"message\":\"internal boom\"}}}\n\n",
        ))]))
        .await;
        assert!(output.starts_with("event: error\n"), "{output}");
        assert!(output.contains("\"type\":\"api_error\""), "{output}");
        assert!(output.contains("internal boom"), "{output}");
        assert!(!output.contains("ended before response start"), "{output}");
    }

    #[tokio::test]
    async fn test_data_error_frame_rpc_array_and_string_error() {
        // RPC 数组包装(对齐 CPA UnwrapGoogleRPCErrorObjectBytes)与字符串 error
        let output = collect_antigravity_output(stream::iter(vec![Ok(Bytes::from(
            "data: [{\"error\":{\"code\":8,\"message\":\"quota\",\"status\":\"RESOURCE_EXHAUSTED\"}}]\n\n",
        ))]))
        .await;
        assert!(output.contains("\"type\":\"rate_limit_error\""), "{output}");
        assert!(output.contains("quota"), "{output}");
        let output = collect_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"error\":\"upstream overloaded\"}\n\n",
        ))]))
        .await;
        assert!(output.contains("\"type\":\"api_error\""), "{output}");
        assert!(output.contains("upstream overloaded"), "{output}");
    }

    #[tokio::test]
    async fn test_malformed_after_visible_text_finishes_with_message_stop() {
        // 对齐 CPA cf07c78a:已有可见文本时 MALFORMED 不报错,正常收尾
        let output = collect_output(stream::iter(vec![Ok(Bytes::from(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hi\"}]}}],\"modelVersion\":\"m\"}\n\ndata: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[]},\"finishReason\":\"MALFORMED_FUNCTION_CALL\"}],\"usageMetadata\":{\"promptTokenCount\":3,\"candidatesTokenCount\":1}}\n\ndata: [DONE]\n\n",
        ))]))
        .await;
        assert!(!output.contains("event: error"), "{output}");
        assert!(output.contains("\"stop_reason\":\"end_turn\""), "{output}");
        assert!(output.contains("event: message_stop"), "{output}");
    }
}
