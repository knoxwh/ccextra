use crate::sse::emit;
use bytes::Bytes;
use serde_json::{Value, json};

/// 工具参数 delta 非空才算产出;custom_tool_call_input 不计入
pub(crate) fn is_meaningful_output_delta(root: &Value, event_type: &str) -> bool {
    let meaningful = matches!(
        event_type,
        "response.output_text.delta"
            | "response.refusal.delta"
            | "response.reasoning_text.delta"
            | "response.reasoning_summary_text.delta"
            | "response.function_call_arguments.delta"
    );
    if !meaningful {
        return false;
    }
    root.get("delta")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
}

/// message item content 数组里的 output_text / refusal 拼接(文本兜底共用)
pub(crate) fn extract_output_text(content: Option<&Value>) -> String {
    let mut text = String::new();
    if let Some(parts) = content.and_then(|v| v.as_array()) {
        for part in parts {
            text.push_str(message_part_text(part).unwrap_or(""));
        }
    }
    text
}

/// message content part 的可见文本:output_text 取 text;refusal 取 refusal,空则回退 text
/// (对齐 CPA ca459712c codex_claude_response:refusal part 按文本下发)
pub(crate) fn message_part_text(part: &Value) -> Option<&str> {
    let text = || part.get("text").and_then(|v| v.as_str());
    match part.get("type").and_then(|v| v.as_str())? {
        "output_text" => text(),
        "refusal" => part
            .get("refusal")
            .and_then(|v| v.as_str())
            .filter(|r| !r.is_empty())
            .or_else(text),
        _ => None,
    }
}

/// content_part 是否为文本类(output_text / refusal)
pub(crate) fn is_text_part_type(part_type: Option<&str>) -> bool {
    matches!(part_type, Some("output_text" | "refusal"))
}

/// 空 incomplete 终态(对齐 CPA IsCodexTerminalEmptyIncomplete):上游静默中止
/// ——无任何输出 delta、无已完成 output item、response.output 空,且
/// output_tokens 为显式整数 0(缺失/null/浮点/非零一律不算)。
/// 同时支持 SSE 包装 `{"type":"response.incomplete","response":{...}}` 与
/// REST 顶层 `{"object":"response","status":"incomplete",...}`。
pub fn is_terminal_empty_incomplete(
    root: &Value,
    saw_output_delta: bool,
    output_items_seen: usize,
) -> bool {
    let ty = root.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let response = if ty == "response.incomplete" {
        let Some(r) = root.get("response") else {
            return false;
        };
        r
    } else if ty.is_empty()
        && root.get("object").and_then(|v| v.as_str()) == Some("response")
        && root.get("status").and_then(|v| v.as_str()) == Some("incomplete")
    {
        root
    } else {
        return false;
    };
    if saw_output_delta || output_items_seen > 0 {
        return false;
    }
    let has_output_items = response
        .get("output")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| !arr.is_empty());
    if has_output_items {
        return false;
    }
    let Some(tokens) = response.pointer("/usage/output_tokens") else {
        return false;
    };
    // 显式整数 0(缺失/null/浮点/非零一律不算;与 as_i64 联合排除 0.0)
    tokens.as_i64() == Some(0) && tokens == &serde_json::Value::from(0)
}

/// 流内 error / response.failed 事件 → (err_type, message)(对齐 codexStreamErrorToClaudeError)
pub(crate) fn stream_error_parts(root: &Value) -> (String, String) {
    let error = root.get("error");
    let mut err_type = error
        .and_then(|e| e.get("type"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if err_type.is_empty() {
        err_type = root
            .get("error_type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
    }
    if err_type.is_empty() {
        err_type = "api_error".to_string();
    }
    let code = error
        .and_then(|e| e.get("code"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let mut message = error
        .and_then(|e| e.get("message"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if message.is_empty() {
        message = root
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
    }
    if message.is_empty() {
        message.clone_from(&code);
    }
    if message.is_empty() {
        message.clone_from(&err_type);
    }
    if code == "cyber_policy" || err_type == "invalid_request" {
        err_type = "invalid_request_error".to_string();
    }
    (err_type, message)
}

/// 流内 error 事件 → Anthropic error JSON(非流聚合 SSE 遇 error/response.failed 复用)
pub(crate) fn stream_error_value(root: &Value) -> Value {
    let (err_type, message) = stream_error_parts(root);
    json!({
        "type": "error",
        "error": {
            "type": err_type,
            "message": message
        }
    })
}

/// 流内 error 事件 → anthropic error(对齐 codexStreamErrorToClaudeError)
pub(crate) fn stream_error_frame(root: &Value) -> Bytes {
    let (err_type, message) = stream_error_parts(root);
    emit::error_event_typed(&err_type, &message)
}

/// stop_reason 提取(对齐 codexStopReason):
/// stop_reason > incomplete_details.reason > stop_sequence 推断
pub fn codex_stop_reason(r: &Value) -> String {
    if let Some(sr) = r.get("stop_reason").and_then(|v| v.as_str())
        && !sr.is_empty()
    {
        if sr == "stop" && stop_sequence(r).is_some() {
            return "stop_sequence".to_string();
        }
        return sr.to_string();
    }
    if let Some(reason) = r
        .pointer("/incomplete_details/reason")
        .and_then(|v| v.as_str())
        && !reason.is_empty()
    {
        return reason.to_string();
    }
    if stop_sequence(r).is_some() {
        return "stop_sequence".to_string();
    }
    String::new()
}

pub fn stop_sequence(r: &Value) -> Option<String> {
    r.get("stop_sequence")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// stop_reason → anthropic(对齐 mapCodexStopReasonToClaude)
pub fn map_stop_reason(stop_reason: &str, has_tool_use: bool) -> String {
    if has_tool_use {
        return "tool_use".to_string();
    }
    match stop_reason {
        "" | "stop" | "completed" => "end_turn".to_string(),
        "max_tokens" | "max_output_tokens" | "max_prompt_tokens" | "max_time_limit" => {
            "max_tokens".to_string()
        }
        // 无工具调用时参考实现把 tool 类原因映射为 end_turn
        "tool_use" | "tool_calls" | "function_call" => "end_turn".to_string(),
        "content_filter" => "refusal".to_string(),
        "end_turn"
        | "stop_sequence"
        | "pause_turn"
        | "refusal"
        | "model_context_window_exceeded" => stop_reason.to_string(),
        _ => "end_turn".to_string(),
    }
}

/// tool id 清洗:非法字符 → _,超 64 用 hash shorten
/// (对齐 SanitizeClaudeToolID + shortenCodexCallIDIfNeeded)
pub fn sanitize_tool_id(id: &str) -> String {
    let out: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    shorten_if_needed(&out)
}

/// 超 64 字符确定性截短(对齐 shortenCodexCallIDIfNeeded / shorten_call_id)
fn shorten_if_needed(id: &str) -> String {
    const LIMIT: usize = 64;
    if id.len() <= LIMIT {
        return id.to_string();
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(id.as_bytes());
    let suffix = format!("_{}", hex::encode(&digest[..8]));
    let prefix_len = id.floor_char_boundary(LIMIT.saturating_sub(suffix.len()));
    format!("{}{}", &id[..prefix_len], suffix)
}
