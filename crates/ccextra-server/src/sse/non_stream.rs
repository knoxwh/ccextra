// OpenAI 非流式响应 → Anthropic messages 非流式 JSON
//
// Claude Code 主对话恒走流式;非流式请求(标题生成 / /compact 摘要 /
// count_tokens 失败回退等)收到上游 JSON 时,须转回 Anthropic messages
// 形状,否则 SDK 无法解析。对齐 ConvertCodexResponseToClaudeNonStream
// (responses)与 openai chat message 结构。
//
// claude 直通协议上游返回的已是 Anthropic 形状,不经过本模块。

use bytes::Bytes;
use futures::Stream;
use serde_json::{Value, json};
use std::collections::HashMap;

use super::chat::map_finish_reason;
use super::parser::{SseEvent, SseParser};
use super::replay_cache::ResponsesTerminalAccumulator;
use super::responses::compensations::{is_meaningful_output_delta, stream_error_value};
use super::responses::{
    codex_stop_reason, is_terminal_empty_incomplete, map_stop_reason, sanitize_tool_id,
    stop_sequence, web_search_result_content,
};
use ccextra_core::convert::{
    CODEX_COMMENTARY_SIGNATURE_MARKER, fix_json_quotes, is_valid_gpt_reasoning_signature,
    is_valid_grok_encrypted_content,
};
use ccextra_core::doom_loop::{is_confident, parse_trigger};

/// redacted_thinking 前缀(对齐 sse/responses/thinking.rs)
const CLAUDE_RESPONSES_REDACTED_THINKING_PREFIX: &str = "claude-redacted-thinking:";

/// OpenAI responses 非流式 body → Anthropic messages body
///
/// `tool_names`:short→original 工具名还原表(请求转换侧产出;无则原样)
pub fn responses_to_anthropic(
    body: &Value,
    tool_names: Option<&HashMap<String, String>>,
) -> Option<Value> {
    let ty = body.get("type").and_then(|v| v.as_str()).unwrap_or("");
    // SSE 完成信封 {"type":...,"response":{...}} 或官方 REST 顶层 Response
    // (object==response);错误 body 无 response,维持 None 不误转
    let is_wrapper = ty == "response.completed" || ty == "response.incomplete";
    let is_rest = body.get("object").and_then(|v| v.as_str()) == Some("response");
    if !is_wrapper && !is_rest {
        return None;
    }
    let response = if is_wrapper {
        body.get("response")
    } else {
        Some(body)
    }?;

    // doom loop 检测:终态响应对象上的 doom_loop_check 字段(对齐 grok-build
    // 双路报告),置信信号返回错误而非正常响应(CC 自动重试即重采样)
    if let Some(err) = terminal_doom_loop_error(response) {
        return Some(err);
    }

    // 上游静默中止(0 token 空 incomplete):返回错误而非伪成功空消息
    // (对齐 CPA IsCodexTerminalEmptyIncomplete;覆盖 SSE 包装与 REST 顶层 Response)
    if is_terminal_empty_incomplete(body, false, 0) {
        tracing::warn!("responses 非流收到 0 token 空 incomplete,返回错误触发 CC 重试");
        return Some(json!({
            "type": "error",
            "error": {
                "type": "api_error",
                "message": "upstream terminated with incomplete empty response (0 tokens)"
            }
        }));
    }

    let mut content: Vec<Value> = Vec::new();
    let mut has_tool_use = false;

    if let Some(output) = response.get("output").and_then(|v| v.as_array()) {
        for item in output {
            match item.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                "reasoning" => {
                    // summary + content 拼接(对齐 CPA codex_openai_response.go)
                    let mut text = String::new();
                    // summary:拼接全部非空 summary_text,多段以 "\n\n" 分隔(对齐流式分隔符)
                    if let Some(summary) = item.get("summary").and_then(|v| v.as_array()) {
                        for part in summary {
                            if part.get("type").and_then(|t| t.as_str()) == Some("summary_text")
                                && let Some(t) = part.get("text").and_then(|v| v.as_str())
                                && !t.is_empty()
                            {
                                if !text.is_empty() {
                                    text.push_str("\n\n");
                                }
                                text.push_str(t);
                            }
                        }
                    }
                    // content:遍历全部 reasoning_text,直接累加
                    if let Some(content_arr) = item.get("content").and_then(|v| v.as_array()) {
                        for part in content_arr {
                            if part.get("type").and_then(|t| t.as_str()) == Some("reasoning_text")
                                && let Some(t) = part.get("text").and_then(|v| v.as_str())
                                && !t.is_empty()
                            {
                                text.push_str(t);
                            }
                        }
                    }
                    let signature = item
                        .get("encrypted_content")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    // redacted_thinking 直接通过,普通签名验证 GPT Fernet 或 Grok 格式
                    let is_redacted =
                        signature.starts_with(CLAUDE_RESPONSES_REDACTED_THINKING_PREFIX);
                    let valid_signature = if !signature.is_empty()
                        && (is_redacted
                            || is_valid_gpt_reasoning_signature(&signature)
                            || is_valid_grok_encrypted_content(&signature))
                    {
                        signature
                    } else {
                        String::new()
                    };
                    if !text.is_empty() || !valid_signature.is_empty() {
                        let block_type = if is_redacted {
                            "redacted_thinking"
                        } else {
                            "thinking"
                        };
                        let mut block = json!({"type": block_type, block_type: text});
                        if is_redacted {
                            if !valid_signature.is_empty() {
                                block["redacted_thinking_data"] =
                                    json!(valid_signature.trim_start_matches(
                                        CLAUDE_RESPONSES_REDACTED_THINKING_PREFIX
                                    ));
                            }
                        } else {
                            // thinking 块必须包含 signature 字段（对齐 sub2api 412718edf）
                            block["signature"] = if !valid_signature.is_empty() {
                                json!(valid_signature)
                            } else {
                                json!("")
                            };
                        }
                        content.push(block);
                    }
                }
                "message" => {
                    // 对齐 CPA 376015c3/531721bf:commentary preamble → thinking+marker
                    let commentary =
                        item.get("phase").and_then(|v| v.as_str()) == Some("commentary");
                    if let Some(parts) = item.get("content").and_then(|v| v.as_array()) {
                        for part in parts {
                            // output_text / refusal(对齐 CPA ca459712c)
                            if let Some(t) =
                                crate::sse::responses::compensations::message_part_text(part)
                            {
                                if t.is_empty() {
                                    continue;
                                }
                                if commentary {
                                    content.push(json!({
                                        "type": "thinking",
                                        "thinking": t,
                                        "signature": CODEX_COMMENTARY_SIGNATURE_MARKER,
                                    }));
                                } else {
                                    content.push(json!({"type": "text", "text": t}));
                                }
                            }
                        }
                    }
                }
                "function_call" | "custom_tool_call" => {
                    has_tool_use = true;
                    let is_custom =
                        item.get("type").and_then(|v| v.as_str()) == Some("custom_tool_call");
                    let id = sanitize_tool_id(
                        item.get("call_id").and_then(|v| v.as_str()).unwrap_or(""),
                    );
                    let raw_name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    // 请求侧超长名缩短后,响应侧还原原名(对齐 buildReverseMap...)
                    let name = tool_names
                        .and_then(|rev| rev.get(raw_name))
                        .cloned()
                        .unwrap_or_else(|| raw_name.to_string());
                    let input = if is_custom {
                        // custom 工具 input 是字符串,包成 {"input": str}(对齐响应转换 custom 分支)
                        let raw = item.get("input").and_then(|v| v.as_str()).unwrap_or("");
                        json!({"input": raw})
                    } else {
                        item.get("arguments")
                            .and_then(|v| v.as_str())
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                            .filter(|v| v.is_object())
                            .unwrap_or_else(|| json!({}))
                    };
                    content
                        .push(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
                }
                "web_search_call" => {
                    // server_tool_use + web_search_tool_result(对齐 appendCodexWebSearchNonStreamContent)
                    let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    if id.is_empty() {
                        continue;
                    }
                    let query = item
                        .pointer("/action/query")
                        .and_then(|v| v.as_str())
                        .or_else(|| item.get("query").and_then(|v| v.as_str()))
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let results = web_search_result_content(item, item);
                    if query.is_empty() && results.is_empty() {
                        continue;
                    }
                    let mut use_block = json!({
                        "type": "server_tool_use",
                        "id": id,
                        "name": "web_search",
                        "input": {}
                    });
                    if !query.is_empty() {
                        use_block["input"] = json!({"query": query});
                    }
                    content.push(use_block);
                    let mut result_block = json!({
                        "type": "web_search_tool_result",
                        "tool_use_id": id,
                        "content": []
                    });
                    if !results.is_empty() {
                        result_block["content"] = Value::Array(results);
                    }
                    content.push(result_block);
                }
                _ => {}
            }
        }
    }

    // usage:cached 从 input 扣,cache_write 映射为 cache_creation_input_tokens
    // (对齐 extractResponsesUsage / CPA 893abbab)
    let (input_tokens, output_tokens, cached, cache_write, thinking_tokens) = response
        .get("usage")
        .map_or((0, 0, 0, 0, -1), super::extract_usage_responses);

    let stop_reason = map_stop_reason(&codex_stop_reason(response), has_tool_use);
    let stop_seq = stop_sequence(response);
    Some(build_message(
        response,
        content,
        &stop_reason,
        stop_seq,
        MessageUsage {
            input_tokens,
            output_tokens,
            cached,
            cache_write,
            thinking_tokens,
        },
    ))
}

/// 终态响应对象上的 doom_loop_check 置信检查(对齐 grok-build is_confident)
///
/// 置信(thinking channel tail_repetition ≤ 64)返回 anthropic error body,
/// CC 收到自动重试即重采样;非置信返回 None 走正常转换。
fn terminal_doom_loop_error(response: &Value) -> Option<Value> {
    let triggers = response
        .pointer("/doom_loop_check/triggers")
        .and_then(|v| v.as_array())?;
    for raw in triggers.iter().filter_map(|t| t.as_str()) {
        let signal = parse_trigger(raw);
        if is_confident(&signal) {
            tracing::warn!(
                trigger = raw,
                "doom loop 置信信号(非流),返回错误触发 CC 重采样"
            );
            return Some(json!({
                "type": "error",
                "error": {
                    "type": "api_error",
                    "message": format!("doom loop detected: {raw}")
                }
            }));
        }
        tracing::warn!(trigger = raw, "doom loop 非置信信号(非流),warn-only");
    }
    None
}

/// 非流入口聚合上游 Responses SSE 的结果(Codex OAuth 强制 stream=true 场景)。
#[derive(Debug)]
pub(crate) enum CollectedResponsesSse {
    /// 已拿到补齐 output 后的 response.completed / response.incomplete 事件 JSON
    Terminal(Value),
    /// 流内 error / response.failed / 0-token 空 incomplete(直接映射 502,不落账)
    Error(Value),
}

/// 非流聚合 Responses SSE 的传输/中断错误。
#[derive(Debug)]
pub(crate) enum SseCollectError {
    Idle(&'static str),
    Transport(std::io::Error),
    IncompleteEof,
}

/// 消费上游 Responses SSE 流直到终态或错误事件(对齐 CPA codex_executor_execute 非流聚合)。
/// 收到 response.completed / response.incomplete / error / response.failed 后立即返回,
/// 不空等上游 EOF;EOF 前未见终态返回 `IncompleteEof`。
pub(crate) async fn collect_responses_sse_terminal<S>(
    stream: S,
) -> Result<CollectedResponsesSse, SseCollectError>
where
    S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    let mut stream = Box::pin(stream);
    let mut parser = SseParser::new();
    let mut acc = ResponsesTerminalAccumulator::default();
    let mut saw_output_delta = false;
    let mut output_items_seen = 0usize;

    loop {
        let chunk = match super::next_upstream_chunk(&mut stream).await {
            Ok(Some(Ok(c))) => c,
            Ok(Some(Err(e))) => return Err(SseCollectError::Transport(e)),
            Ok(None) => break,
            Err(msg) => return Err(SseCollectError::Idle(msg)),
        };
        for ev in parser.push(&chunk) {
            if let Some(done) = process_non_stream_sse_event(
                &mut acc,
                &mut saw_output_delta,
                &mut output_items_seen,
                &ev,
            ) {
                return Ok(done);
            }
        }
    }
    for ev in parser.finish() {
        if let Some(done) = process_non_stream_sse_event(
            &mut acc,
            &mut saw_output_delta,
            &mut output_items_seen,
            &ev,
        ) {
            return Ok(done);
        }
    }
    Err(SseCollectError::IncompleteEof)
}

fn process_non_stream_sse_event(
    acc: &mut ResponsesTerminalAccumulator,
    saw_output_delta: &mut bool,
    output_items_seen: &mut usize,
    ev: &SseEvent,
) -> Option<CollectedResponsesSse> {
    let mut root: Value = serde_json::from_str(&ev.data).ok()?;
    let event_type = match root.get("type").and_then(|v| v.as_str()) {
        Some(ty) => ty.to_string(),
        None => {
            let ty = ev.event.as_deref().unwrap_or("").to_string();
            if !ty.is_empty()
                && let Some(obj) = root.as_object_mut()
            {
                obj.insert("type".to_string(), Value::String(ty.clone()));
            }
            ty
        }
    };
    if is_meaningful_output_delta(&root, &event_type) {
        *saw_output_delta = true;
    }
    match event_type.as_str() {
        "error" => Some(CollectedResponsesSse::Error(stream_error_value(&root))),
        "response.failed" => {
            let mut failed_root = root.clone();
            if failed_root.get("error").is_none()
                && let Some(err) = failed_root.pointer("/response/error")
            {
                failed_root["error"] = err.clone();
            }
            Some(CollectedResponsesSse::Error(stream_error_value(
                &failed_root,
            )))
        }
        "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
            acc.collect_reasoning_delta(&root);
            None
        }
        "response.output_item.done" => {
            if acc.collect_output_item_done(&root) {
                *output_items_seen += 1;
            }
            None
        }
        "response.completed" | "response.incomplete" => {
            if is_terminal_empty_incomplete(&root, *saw_output_delta, *output_items_seen) {
                tracing::warn!("responses 非流聚合收到 0 token 空 incomplete,返回错误触发 CC 重试");
                return Some(CollectedResponsesSse::Error(json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": "upstream terminated with incomplete empty response (0 tokens)"
                    }
                })));
            }
            Some(CollectedResponsesSse::Terminal(
                acc.patch_terminal_output(root),
            ))
        }
        _ => None,
    }
}

/// OpenAI chat 非流式 body → Anthropic messages body
pub fn openai_chat_to_anthropic(body: &Value) -> Option<Value> {
    let choice = body.pointer("/choices/0")?;
    let message = choice.get("message")?;
    let finish_reason = choice
        .get("finish_reason")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let mut content: Vec<Value> = Vec::new();
    let mut has_tool_use = false;

    // reasoning → thinking(多供应商拼写,对齐 collectOpenAIReasoningTexts:
    // reasoning_content / reasoning_details[] / reasoning / thinking)。
    // 全部拼成一块,避免同义字段各推一块 thinking。
    let mut reasoning_texts = Vec::new();
    if let Some(r) = message.get("reasoning_content") {
        let text = collect_reasoning_value(r);
        if !text.is_empty() {
            reasoning_texts.push(text);
        }
    }
    // reasoning_details[](加密条目跳过,text/reasoning/thinking/summary 取首个)
    if let Some(Value::Array(details)) = message.get("reasoning_details") {
        for item in details {
            if item.get("encrypted_content").is_some() || item.get("data").is_some() {
                continue;
            }
            for field in ["text", "reasoning", "thinking", "summary"] {
                if let Some(v) = item.get(field) {
                    let text = collect_reasoning_value(v);
                    if !text.is_empty() {
                        reasoning_texts.push(text);
                    }
                    break;
                }
            }
        }
    }
    for field in ["reasoning", "thinking"] {
        if let Some(r) = message.get(field) {
            let text = collect_reasoning_value(r);
            if !text.is_empty() {
                reasoning_texts.push(text);
            }
        }
    }
    if !reasoning_texts.is_empty() {
        content.push(json!({
            "type": "thinking",
            // 多段 reasoning 来自不同字段(reasoning_content / details / reasoning),
            // 用换行分隔;流式 join("") 拼的是同一条 reasoning 的连续 delta,
            // 两者语义不同,不强行对齐
            "thinking": reasoning_texts.join("\n"),
            "signature": ""
        }));
    }

    // content:text 字符串或 typed parts 数组(对齐 CPA 6044c5d1
    // appendOpenAINonStreamingMessageContent;不做 content 内 tool_calls)
    match message.get("content") {
        Some(Value::String(s)) if !s.is_empty() => {
            content.push(json!({"type": "text", "text": s}));
        }
        Some(Value::Array(parts)) => {
            append_openai_chat_content_parts(parts, &mut content);
        }
        _ => {}
    }

    // tool_calls
    let mut args_buf = String::new();
    if let Some(calls) = message.get("tool_calls").and_then(|v| v.as_array()) {
        for call in calls {
            has_tool_use = true;
            let id = sanitize_tool_id(call.get("id").and_then(|v| v.as_str()).unwrap_or(""));
            let name = call
                .pointer("/function/name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            args_buf.clear();
            collect_json_string(call.pointer("/function/arguments"), &mut args_buf);
            // 解析前先修单引号(对齐 util.FixJSON):部分上游输出非标准 JSON
            let fixed = fix_json_quotes(&args_buf);
            let input = if fixed.trim().is_empty() {
                json!({})
            } else {
                match serde_json::from_str::<Value>(&fixed) {
                    Ok(v) if v.is_object() => v,
                    _ => json!({}),
                }
            };
            content.push(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
        }
    }

    // usage:prompt_tokens/completion_tokens(+ cache_write,对齐 CPA extractOpenAIUsage)
    let (input_tokens, output_tokens, cached, cache_write) = body
        .get("usage")
        .map_or((0, 0, 0, 0), super::extract_usage_chat);

    // reasoning-only 空回合兜底(对齐流式 finalize 与 sub2api
    // chatMessageToAnthropicBlocks:text=="" 且无 tool_calls 时 text=reasoning),
    // 避免非流式请求拿到零可见内容回合。
    let has_text = content
        .iter()
        .any(|b| b.get("type").and_then(|v| v.as_str()) == Some("text"));
    if !has_text && !has_tool_use && !reasoning_texts.is_empty() {
        content.push(json!({"type": "text", "text": reasoning_texts.join("\n")}));
    }

    let stop_reason = map_nonstream_finish_reason(finish_reason, has_tool_use);
    Some(build_message(
        body,
        content,
        stop_reason,
        None,
        MessageUsage {
            input_tokens,
            output_tokens,
            cached,
            cache_write,
            thinking_tokens: -1, // chat 路径无 thinking_tokens
        },
    ))
}

/// 非流式 stop_reason(对齐 CPA c449529e mapOpenAINonStreamFinishReasonToAnthropic):
/// 有工具调用且非 length/content_filter 一律 tool_use,不校验 args;
/// 流式仍走 resolve_finish_reason 的 args 校验。
fn map_nonstream_finish_reason(finish_reason: &str, has_tool_call: bool) -> &'static str {
    if has_tool_call && finish_reason != "length" && finish_reason != "content_filter" {
        return "tool_use";
    }
    map_finish_reason(finish_reason)
}

struct MessageUsage {
    input_tokens: i64,
    output_tokens: i64,
    cached: i64,
    cache_write: i64,
    thinking_tokens: i64,
}

/// 组装 Anthropic messages 非流式响应(基础形状)
fn build_message(
    source: &Value,
    content: Vec<Value>,
    stop_reason: &str,
    stop_sequence: Option<String>,
    usage: MessageUsage,
) -> Value {
    let mut out = json!({
        "id": source.get("id").and_then(|v| v.as_str()).unwrap_or(""),
        "type": "message",
        "role": "assistant",
        "model": source.get("model").and_then(|v| v.as_str()).unwrap_or(""),
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": stop_sequence.map_or(Value::Null, Value::String),
        "usage": {"input_tokens": usage.input_tokens, "output_tokens": usage.output_tokens}
    });
    if usage.cached > 0 {
        out["usage"]["cache_read_input_tokens"] = json!(usage.cached);
    }
    if usage.cache_write > 0 {
        out["usage"]["cache_creation_input_tokens"] = json!(usage.cache_write);
    }
    // 对齐 CPA e365ab0c:thinking_tokens ≥ 0 时写入
    if usage.thinking_tokens >= 0 {
        out["usage"]["output_tokens_details"] = json!({"thinking_tokens": usage.thinking_tokens});
    }
    out
}

/// 非流 content parts 数组 → thinking/text 块
/// (对齐 CPA appendOpenAINonStreamingMessageContent 的 text/thinking/reasoning;
/// 未知 type 只 flush,不透传;不做 tool_calls-in-content)
fn append_openai_chat_content_parts(parts: &[Value], content: &mut Vec<Value>) {
    let mut text_buf = String::new();
    let mut thinking_buf = String::new();

    let flush_text = |buf: &mut String, content: &mut Vec<Value>| {
        if !buf.is_empty() {
            content.push(json!({"type": "text", "text": buf.as_str()}));
            buf.clear();
        }
    };
    let flush_thinking = |buf: &mut String, content: &mut Vec<Value>| {
        if !buf.is_empty() {
            content.push(json!({
                "type": "thinking",
                "thinking": buf.as_str(),
                "signature": ""
            }));
            buf.clear();
        }
    };

    for part in parts {
        match part.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "text" => {
                let t = part.get("text").and_then(|v| v.as_str()).unwrap_or("");
                if !t.is_empty() {
                    flush_thinking(&mut thinking_buf, content);
                    text_buf.push_str(t);
                }
            }
            "thinking" | "reasoning" => {
                let t = extract_content_part_thinking_text(part);
                // 对齐 CPA 69637a66:仅空白不能新开 thinking;已有有效内容时可续写空白
                if !thinking_buf.is_empty() || !t.trim().is_empty() {
                    flush_text(&mut text_buf, content);
                    thinking_buf.push_str(&t);
                }
            }
            _ => {
                flush_thinking(&mut thinking_buf, content);
                flush_text(&mut text_buf, content);
            }
        }
    }
    flush_thinking(&mut thinking_buf, content);
    flush_text(&mut text_buf, content);
}

/// 从 content part 抽取 thinking 文本(对齐 CPA extractOpenAIContentPartThinkingText;
/// 嵌套 text parts 用 "" 拼接,不用顶层 reasoning 的换行语义)
fn extract_content_part_thinking_text(part: &Value) -> String {
    for field in ["thinking", "reasoning", "reasoning_content", "text"] {
        if let Some(v) = part.get(field) {
            let mut texts = Vec::new();
            collect_part_thinking_fragments(v, &mut texts);
            if !texts.is_empty() {
                return texts.join("");
            }
        }
    }
    String::new()
}

fn collect_part_thinking_fragments(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::String(s) if !s.is_empty() => out.push(s.clone()),
        Value::Array(arr) => {
            for item in arr {
                collect_part_thinking_fragments(item, out);
            }
        }
        Value::Object(obj) => {
            if let Some(Value::String(s)) = obj.get("text")
                && !s.is_empty()
            {
                out.push(s.clone());
            }
        }
        _ => {}
    }
}

/// reasoning_content:字符串 / 对象 {text} / 数组(对齐 collectOpenAIReasoningTexts)
fn collect_reasoning_value(v: &Value) -> String {
    let mut out = String::new();
    match v {
        Value::String(s) => push_text(&mut out, s),
        Value::Object(_) => {
            if let Some(t) = v.get("text").and_then(|x| x.as_str()) {
                push_text(&mut out, t);
            }
        }
        Value::Array(items) => {
            for item in items {
                if let Some(s) = item.as_str() {
                    push_text(&mut out, s);
                } else if let Some(t) = item.get("text").and_then(|x| x.as_str()) {
                    push_text(&mut out, t);
                }
            }
        }
        _ => {}
    }
    out
}

/// JSON 字符串段(字符串直接合并;对象/数组用 compact 文本)
fn collect_json_string(v: Option<&Value>, out: &mut String) {
    match v {
        Some(Value::String(s)) => out.push_str(s),
        Some(other) => out.push_str(&other.to_string()),
        None => {}
    }
}

fn push_text(out: &mut String, s: &str) {
    let t = s.trim();
    if !t.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_responses_nonstream_refusal_part_as_text() {
        // 对齐 CPA ca459712c:refusal part 取 refusal,空则回退 text
        let body = json!({
            "object": "response",
            "status": "completed",
            "output": [{
                "type": "message",
                "content": [
                    {"type": "refusal", "refusal": "no"},
                    {"type": "refusal", "refusal": "", "text": "fallback"}
                ]
            }],
            "usage": {"input_tokens": 1, "output_tokens": 1}
        });
        let out = responses_to_anthropic(&body, None).unwrap();
        assert_eq!(out["content"][0]["text"], "no");
        assert_eq!(out["content"][1]["text"], "fallback");
    }

    #[test]
    fn test_responses_nonstream_rest_top_level() {
        // 官方 REST 非流响应:顶层 object=response(无包裹信封)
        let body = json!({
            "id": "resp_9",
            "object": "response",
            "status": "completed",
            "model": "gpt-5.6-terra",
            "output": [{
                "type": "message",
                "content": [{"type": "output_text", "text": "rest hi"}]
            }],
            "usage": {"input_tokens": 50, "output_tokens": 3}
        });
        let out = responses_to_anthropic(&body, None).unwrap();
        assert_eq!(out["type"], "message");
        assert_eq!(out["content"][0]["text"], "rest hi");
        assert_eq!(out["stop_reason"], "end_turn");
        assert_eq!(out["usage"]["output_tokens"], 3);
    }

    #[test]
    fn test_responses_nonstream_text() {
        let body = json!({
            "type": "response.completed",
            "response": {
                "id": "r1",
                "model": "gpt-5",
                "output": [{
                    "type": "message",
                    "content": [{"type": "output_text", "text": "hello"}]
                }],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 100, "output_tokens": 5,
                          "input_tokens_details": {"cached_tokens": 80}}
            }
        });
        let out = responses_to_anthropic(&body, None).unwrap();
        assert_eq!(out["type"], "message");
        assert_eq!(out["content"][0]["type"], "text");
        assert_eq!(out["content"][0]["text"], "hello");
        assert_eq!(out["stop_reason"], "end_turn");
        assert_eq!(out["usage"]["input_tokens"], 20);
        assert_eq!(out["usage"]["cache_read_input_tokens"], 80);
    }

    #[test]
    fn test_chat_nonstream_cache_write_tokens() {
        // 对齐 CPA extractOpenAIUsage:cache_write_tokens → cache_creation_input_tokens
        let body = json!({
            "id": "chatcmpl_1",
            "model": "gpt-test",
            "choices": [{"message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 200,
                "prompt_tokens_details": {"cached_tokens": 800, "cache_write_tokens": 150}
            }
        });
        let out = openai_chat_to_anthropic(&body).unwrap();
        assert_eq!(out["usage"]["input_tokens"], 50);
        assert_eq!(out["usage"]["cache_read_input_tokens"], 800);
        assert_eq!(out["usage"]["cache_creation_input_tokens"], 150);
        assert_eq!(out["usage"]["output_tokens"], 200);
    }

    #[test]
    fn test_responses_nonstream_cache_write_tokens() {
        // 对齐 CPA 893abbab:cache_write_tokens → cache_creation_input_tokens,0 时不发;
        // Anthropic 互斥语义:input_tokens 扣除 cached 与 cache_write
        let body = json!({
            "type": "response.completed",
            "response": {
                "id": "r2",
                "model": "gpt-5",
                "output": [{"type": "message",
                    "content": [{"type": "output_text", "text": "hi"}]}],
                "usage": {"input_tokens": 100, "output_tokens": 5,
                    "input_tokens_details": {"cached_tokens": 80, "cache_write_tokens": 15}}
            }
        });
        let out = responses_to_anthropic(&body, None).unwrap();
        assert_eq!(out["usage"]["input_tokens"], 5); // 100 - 80 - 15
        assert_eq!(out["usage"]["cache_read_input_tokens"], 80);
        assert_eq!(out["usage"]["cache_creation_input_tokens"], 15);

        let body = json!({
            "type": "response.completed",
            "response": {
                "id": "r3",
                "model": "gpt-5",
                "output": [{"type": "message",
                    "content": [{"type": "output_text", "text": "hi"}]}],
                "usage": {"input_tokens": 100, "output_tokens": 5,
                    "input_tokens_details": {"cached_tokens": 80, "cache_write_tokens": 0}}
            }
        });
        let out = responses_to_anthropic(&body, None).unwrap();
        assert_eq!(out["usage"]["input_tokens"], 20); // 100 - 80 - 0
        assert!(out["usage"].get("cache_creation_input_tokens").is_none());
    }

    #[test]
    fn test_responses_nonstream_tool_call() {
        let body = json!({
            "type": "response.completed",
            "response": {
                "id": "r1",
                "model": "gpt-5",
                "output": [{
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "get_weather",
                    "arguments": "{\"city\":\"beijing\"}"
                }],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }
        });
        let out = responses_to_anthropic(&body, None).unwrap();
        assert_eq!(out["content"][0]["type"], "tool_use");
        assert_eq!(out["content"][0]["name"], "get_weather");
        assert_eq!(out["content"][0]["input"]["city"], "beijing");
        assert_eq!(out["stop_reason"], "tool_use");
    }

    #[test]
    fn test_responses_nonstream_reasoning() {
        // summary_text 与 content reasoning_text 拼接
        let body = json!({
            "type": "response.completed",
            "response": {
                "id": "r1",
                "model": "gpt-5",
                "output": [{
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "think step"}],
                    "content": [{"type": "reasoning_text", "text": " step two"}],
                    "encrypted_content": "gAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
                }],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }
        });
        let out = responses_to_anthropic(&body, None).unwrap();
        assert_eq!(out["content"][0]["type"], "thinking");
        assert_eq!(out["content"][0]["thinking"], "think step step two");
        assert_eq!(
            out["content"][0]["signature"],
            "gAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
        );
    }

    #[test]
    fn test_responses_nonstream_grok_encrypted_content_signature() {
        const GROK_CIPHER: &str = "5+C3No7B0G0P2dR5lSbMvwrctRb+B3vLAJ5/VYemHZNuaDbKv8IfNb+4Gyd125rfZtRtG4+iqYjT5uWOZbE44A";
        let body = json!({
            "type": "response.completed",
            "response": {
                "id": "r1",
                "model": "grok-4.6",
                "output": [{
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "grok thinking"}],
                    "encrypted_content": GROK_CIPHER
                }],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }
        });
        let out = responses_to_anthropic(&body, None).unwrap();
        assert_eq!(out["content"][0]["type"], "thinking");
        assert_eq!(out["content"][0]["thinking"], "grok thinking");
        assert_eq!(out["content"][0]["signature"], GROK_CIPHER);
    }

    #[test]
    fn test_responses_nonstream_doom_loop_confident() {
        // 终态置信信号:返回 anthropic error 而非正常响应
        let body = json!({
            "type": "response.completed",
            "response": {
                "id": "r1",
                "model": "grok-4.6",
                "output": [],
                "doom_loop_check": {"triggers": ["tail_repetition:32@thinking"]}
            }
        });
        let out = responses_to_anthropic(&body, None).unwrap();
        assert_eq!(out["type"], "error");
        assert_eq!(out["error"]["type"], "api_error");
        assert!(
            out["error"]["message"]
                .as_str()
                .unwrap()
                .contains("doom loop")
        );
    }

    #[test]
    fn test_responses_nonstream_doom_loop_non_confident() {
        // 非置信信号(response channel):正常转换
        let body = json!({
            "type": "response.completed",
            "response": {
                "id": "r1",
                "model": "grok-4.6",
                "output": [{
                    "type": "message",
                    "content": [{"type": "output_text", "text": "hi"}]
                }],
                "doom_loop_check": {"triggers": ["tail_repetition:32@response"]}
            }
        });
        let out = responses_to_anthropic(&body, None).unwrap();
        assert_eq!(out["type"], "message");
        assert_eq!(out["content"][0]["text"], "hi");
    }

    #[test]
    fn test_chat_nonstream_text_tool() {
        let body = json!({
            "id": "c1",
            "model": "gpt-5",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "hi",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "get_weather", "arguments": "{}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 30, "completion_tokens": 7,
                      "prompt_tokens_details": {"cached_tokens": 10}}
        });
        let out = openai_chat_to_anthropic(&body).unwrap();
        assert_eq!(out["content"][0]["type"], "text");
        assert_eq!(out["content"][1]["type"], "tool_use");
        assert_eq!(out["stop_reason"], "tool_use");
        assert_eq!(out["usage"]["input_tokens"], 20);
        assert_eq!(out["usage"]["cache_read_input_tokens"], 10);
    }

    #[test]
    fn test_chat_nonstream_truncated_tool_args_finish_tool_use() {
        // 对齐 CPA c449529e:非流式有工具调用即 tool_use,不校验 args;
        // 非法 args 的 tool_use 块 input 仍为 {}
        let body = json!({
            "id": "c1",
            "model": "gpt-5",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "write_file", "arguments": "{\"path\":\"/tmp/a"}
                    }]
                },
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 5, "completion_tokens": 5}
        });
        let out = openai_chat_to_anthropic(&body).unwrap();
        assert_eq!(out["stop_reason"], "tool_use");
        assert_eq!(out["content"][0]["type"], "tool_use");
        assert_eq!(out["content"][0]["input"], json!({}));
    }

    fn chat_tool_body(args: &str, finish: &str) -> Value {
        json!({
            "id": "c1",
            "model": "gpt-5",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "write_file", "arguments": args}
                    }]
                },
                "finish_reason": finish
            }],
            "usage": {"prompt_tokens": 5, "completion_tokens": 5}
        })
    }

    #[test]
    fn test_chat_nonstream_invalid_args_stop_maps_tool_use() {
        let out = openai_chat_to_anthropic(&chat_tool_body("{not json", "stop")).unwrap();
        assert_eq!(out["stop_reason"], "tool_use");
        assert_eq!(out["content"][0]["input"], json!({}));
    }

    #[test]
    fn test_chat_nonstream_tool_length_maps_max_tokens() {
        let out =
            openai_chat_to_anthropic(&chat_tool_body("{\"path\":\"/tmp/a\"}", "length")).unwrap();
        assert_eq!(out["stop_reason"], "max_tokens");
    }

    #[test]
    fn test_chat_nonstream_tool_content_filter_maps_refusal() {
        let out =
            openai_chat_to_anthropic(&chat_tool_body("{\"path\":\"/tmp/a\"}", "content_filter"))
                .unwrap();
        assert_eq!(out["stop_reason"], "refusal");
    }

    #[test]
    fn test_chat_nonstream_valid_args_stop_maps_tool_use() {
        let out =
            openai_chat_to_anthropic(&chat_tool_body("{\"path\":\"/tmp/a\"}", "stop")).unwrap();
        assert_eq!(out["stop_reason"], "tool_use");
        assert_eq!(out["content"][0]["input"]["path"], "/tmp/a");
    }

    #[test]
    fn test_chat_nonstream_reasoning_only_emits_text() {
        // 纯 reasoning 回合(无 text / 无 tool)必须产出客户端可接受文本,
        // 与流式 fallback 对齐
        let body = json!({
            "id": "c1",
            "model": "gpt-5",
            "choices": [{
                "message": {"role": "assistant", "reasoning_content": "plan A", "content": ""},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        });
        let out = openai_chat_to_anthropic(&body).unwrap();
        let types: Vec<&str> = out["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert!(types.contains(&"text"), "{types:?}");
        let text = out["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["type"] == "text")
            .unwrap();
        assert_eq!(text["text"], "plan A");
        assert_eq!(out["stop_reason"], "end_turn");
    }

    #[test]
    fn test_chat_nonstream_reasoning_content() {
        let body = json!({
            "id": "c1",
            "model": "gpt-5",
            "choices": [{
                "message": {"role": "assistant", "reasoning_content": "think",
                           "content": ""},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        });
        let out = openai_chat_to_anthropic(&body).unwrap();
        assert_eq!(out["content"][0]["type"], "thinking");
        assert_eq!(out["content"][0]["thinking"], "think");
        assert_eq!(out["stop_reason"], "end_turn");
    }

    #[test]
    fn test_chat_nonstream_reasoning_alias_and_details() {
        // message.reasoning 顶层别名(实测 xAI 网关非流走此字段,对齐
        // collectOpenAIReasoningTexts 拼写集)+ reasoning_details[] 明文条目
        let body = json!({
            "id": "c1",
            "model": "grok-4.6",
            "choices": [{
                "message": {"role": "assistant", "reasoning": "step one",
                           "content": ""},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        });
        let out = openai_chat_to_anthropic(&body).unwrap();
        assert_eq!(out["content"][0]["type"], "thinking");
        assert_eq!(out["content"][0]["thinking"], "step one");

        // 加密条目跳过,明文 summary 取首
        let body2 = json!({
            "id": "c2",
            "model": "grok-4.6",
            "choices": [{
                "message": {"role": "assistant", "content": "",
                    "reasoning_details": [
                        {"type": "encrypted_content", "data": "ENCSIG"},
                        {"type": "summary", "summary": "think sum"}
                    ]},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        });
        let out2 = openai_chat_to_anthropic(&body2).unwrap();
        assert_eq!(out2["content"][0]["type"], "thinking");
        assert_eq!(out2["content"][0]["thinking"], "think sum");

        // 同义字段合并成一块,不拆多块 thinking
        let body3 = json!({
            "id": "c3",
            "model": "grok-4.6",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "reasoning_content": "a",
                    "reasoning": "b",
                    "content": ""
                },
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        });
        let out3 = openai_chat_to_anthropic(&body3).unwrap();
        let thinking: Vec<_> = out3["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["type"] == "thinking")
            .collect();
        assert_eq!(thinking.len(), 1);
        assert_eq!(thinking[0]["thinking"], "a\nb");
    }

    #[test]
    fn test_not_recognized_shape_returns_none() {
        assert!(responses_to_anthropic(&json!({"type": "x"}), None).is_none());
        assert!(openai_chat_to_anthropic(&json!({"choices": []})).is_none());
    }

    #[test]
    fn test_responses_nonstream_tool_name_restored() {
        // 请求侧缩短的名,响应侧还原原名(对齐 buildReverseMap)
        let body = json!({
            "type": "response.completed",
            "response": {
                "id": "r1",
                "model": "gpt-5",
                "output": [{
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "mcp__short",
                    "arguments": "{}"
                }],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }
        });
        let mut rev = HashMap::new();
        rev.insert(
            "mcp__short".to_string(),
            "mcp__long_original_name".to_string(),
        );
        let out = responses_to_anthropic(&body, Some(&rev)).unwrap();
        assert_eq!(out["content"][0]["name"], "mcp__long_original_name");
    }

    #[test]
    fn test_responses_nonstream_custom_tool_call() {
        // custom 工具:input 是字符串,包成 {"input": str} 对象
        let body = json!({
            "type": "response.completed",
            "response": {
                "id": "r1",
                "model": "gpt-5",
                "output": [{
                    "type": "custom_tool_call",
                    "call_id": "call_1",
                    "name": "apply_patch",
                    "input": "patch-data"
                }],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }
        });
        let out = responses_to_anthropic(&body, None).unwrap();
        assert_eq!(out["content"][0]["type"], "tool_use");
        assert_eq!(out["content"][0]["name"], "apply_patch");
        assert_eq!(out["content"][0]["input"]["input"], "patch-data");
        assert_eq!(out["stop_reason"], "tool_use");
    }

    #[test]
    fn test_responses_nonstream_web_search_call() {
        let body = json!({
            "type": "response.completed",
            "response": {
                "id": "r1",
                "model": "gpt-5",
                "output": [{
                    "type": "web_search_call",
                    "id": "ws_1",
                    "action": {"query": "rust async"},
                    "results": [{"url": "https://example.com", "title": "Example"}]
                }],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }
        });
        let out = responses_to_anthropic(&body, None).unwrap();
        assert_eq!(out["content"][0]["type"], "server_tool_use");
        assert_eq!(out["content"][0]["name"], "web_search");
        assert_eq!(out["content"][0]["input"]["query"], "rust async");
        assert_eq!(out["content"][1]["type"], "web_search_tool_result");
        assert_eq!(
            out["content"][1]["content"][0]["url"],
            "https://example.com"
        );
    }

    #[test]
    fn test_chat_nonstream_content_parts_thinking_and_block_order() {
        // 对齐 CPA TestNonStream_ContentPartsArrayThinkingAndBlockOrder
        let body = json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "model": "zai-glm-5-3",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": [
                        {
                            "type": "thinking",
                            "thinking": [
                                {"type": "text", "text": "First "},
                                {"type": "text", "text": "thought."}
                            ],
                            "closed": true
                        },
                        {"type": "text", "text": "hello"}
                    ]
                },
                "finish_reason": "stop"
            }]
        });
        let out = openai_chat_to_anthropic(&body).unwrap();
        let blocks = out["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2, "out={out}");
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["thinking"], "First thought.");
        assert_eq!(blocks[1]["type"], "text");
        assert_eq!(blocks[1]["text"], "hello");

        // 顶层 reasoning_content + 字符串 content → [thinking, text]
        let body2 = json!({
            "id": "chatcmpl-2",
            "object": "chat.completion",
            "model": "deepseek",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "Final answer",
                    "reasoning_content": "Step by step"
                },
                "finish_reason": "stop"
            }]
        });
        let out2 = openai_chat_to_anthropic(&body2).unwrap();
        let blocks2 = out2["content"].as_array().unwrap();
        assert_eq!(blocks2.len(), 2, "out2={out2}");
        assert_eq!(blocks2[0]["type"], "thinking");
        assert_eq!(blocks2[0]["thinking"], "Step by step");
        assert_eq!(blocks2[1]["type"], "text");
        assert_eq!(blocks2[1]["text"], "Final answer");
    }

    #[test]
    fn test_chat_nonstream_whitespace_reasoning_never_opens_thinking() {
        // 对齐 CPA TestNonStream_WhitespaceReasoningNeverOpensThinkingBlock
        // 1) 顶层仅空白 reasoning_content → 不开 thinking
        let body = json!({
            "id": "c1",
            "object": "chat.completion",
            "model": "m",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "Hi",
                    "reasoning_content": " "
                },
                "finish_reason": "stop"
            }]
        });
        let out = openai_chat_to_anthropic(&body).unwrap();
        let blocks = out["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 1, "out={out}");
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "Hi");

        // 2) content-part 仅空白 thinking → 不开 thinking
        let body2 = json!({
            "id": "c2",
            "object": "chat.completion",
            "model": "m",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": " "},
                        {"type": "text", "text": "Hi"}
                    ]
                },
                "finish_reason": "stop"
            }]
        });
        let out2 = openai_chat_to_anthropic(&body2).unwrap();
        let blocks2 = out2["content"].as_array().unwrap();
        assert_eq!(blocks2.len(), 1, "out2={out2}");
        assert_eq!(blocks2[0]["type"], "text");
        assert_eq!(blocks2[0]["text"], "Hi");

        // 3) 已有有效 thinking 后续写空白 → 保留空白
        let body3 = json!({
            "id": "c3",
            "object": "chat.completion",
            "model": "m",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "a"},
                        {"type": "thinking", "thinking": " "},
                        {"type": "thinking", "thinking": "b"},
                        {"type": "text", "text": "Hi"}
                    ]
                },
                "finish_reason": "stop"
            }]
        });
        let out3 = openai_chat_to_anthropic(&body3).unwrap();
        let blocks3 = out3["content"].as_array().unwrap();
        assert_eq!(blocks3.len(), 2, "out3={out3}");
        assert_eq!(blocks3[0]["type"], "thinking");
        assert_eq!(blocks3[0]["thinking"], "a b");
        assert_eq!(blocks3[1]["type"], "text");
        assert_eq!(blocks3[1]["text"], "Hi");
    }

    #[test]
    fn responses_non_stream_web_search_reads_action_sources_and_open_page() {
        let body = json!({
            "id": "resp_ws",
            "object": "response",
            "model": "gpt-5",
            "output": [
                {
                    "type": "web_search_call",
                    "id": "ws_1",
                    "action": {
                        "type": "search",
                        "query": "rust",
                        "sources": [{"url": "https://www.rust-lang.org"}]
                    }
                },
                {
                    "type": "web_search_call",
                    "id": "ws_2",
                    "action": {
                        "type": "open_page",
                        "url": "https://doc.rust-lang.org/std/"
                    }
                }
            ],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });
        let out = responses_to_anthropic(&body, None).unwrap();
        let content = out["content"].as_array().unwrap();
        assert_eq!(content.len(), 4, "out={out}");
        assert_eq!(content[1]["type"], "web_search_tool_result");
        assert_eq!(content[1]["content"][0]["url"], "https://www.rust-lang.org");
        assert_eq!(content[3]["type"], "web_search_tool_result");
        assert_eq!(
            content[3]["content"][0]["url"],
            "https://doc.rust-lang.org/std/"
        );
    }

    #[test]
    fn responses_non_stream_joins_multiple_summary_text_parts() {
        let body = json!({
            "id": "resp_sum",
            "object": "response",
            "model": "gpt-5",
            "output": [{
                "type": "reasoning",
                "summary": [
                    {"type": "summary_text", "text": "Part 1"},
                    {"type": "summary_text", "text": ""},
                    {"type": "summary_text", "text": "Part 2"}
                ]
            }],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });
        let out = responses_to_anthropic(&body, None).unwrap();
        assert_eq!(out["content"][0]["type"], "thinking");
        assert_eq!(out["content"][0]["thinking"], "Part 1\n\nPart 2");
    }

    #[test]
    fn responses_non_stream_rest_empty_incomplete_returns_error() {
        let empty_incomplete = json!({
            "id": "resp_empty_inc",
            "object": "response",
            "status": "incomplete",
            "model": "gpt-5",
            "output": [],
            "usage": {"input_tokens": 10, "output_tokens": 0}
        });
        let err = responses_to_anthropic(&empty_incomplete, None).unwrap();
        assert_eq!(err["type"], "error");
        assert_eq!(err["error"]["type"], "api_error");

        // 已有产出项的 REST incomplete 仍正常转换,不误判
        let non_empty_incomplete = json!({
            "id": "resp_ok_inc",
            "object": "response",
            "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "model": "gpt-5",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "partial"}]
            }],
            "usage": {"input_tokens": 10, "output_tokens": 12}
        });
        let ok = responses_to_anthropic(&non_empty_incomplete, None).unwrap();
        assert_eq!(ok["type"], "message");
        assert_eq!(ok["stop_reason"], "max_tokens");
        assert_eq!(ok["content"][0]["text"], "partial");
    }
}
