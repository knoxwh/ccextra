// Anthropic → OpenAI responses 转换(对齐转换路径字段映射)
//
// 主要映射(逐条一致):
// - system → instructions 字段(合并 text blocks,过滤计费归属块,对齐 codex base_instructions);
//   GPT/Grok 留空 instructions,改发 developer 适配块 + 白名单段落
// - messages → input[]:text→input_text/output_text、thinking(带签名)→reasoning、
//   image→input_image(data/url/file_id)、document|container_upload→input_file、
//   tool_use→function_call、tool_result→function_call_output
//   (遇 thinking/tool_use/tool_result 先 flush 文本 message,对齐 flushMessage 顺序;
//    tool_result 内嵌 image 抽出到随后 user message,output 不携带图片)
// - thinking 处理:GPT/Grok 仅回放带签名的 encrypted reasoning,无签名明文丢弃
//   (对齐 reasoning replay 缓存只认 encrypted_content;其余 responses 上游保留明文)
// - tools → codex tools(原名超 64 缩短 + 唯一 _N 后缀;web_search_* → type:"web_search")、
//   input_schema→parameters(strict=false,剥 cache_control/defer_loading/$schema)
// - 会话中途 role=system 的 tool_addition 定义 → additional_tools 项(Grok 并入顶层 tools)
// - thinking.budget_tokens → reasoning.effort(按 models.json 钳到模型支持档;force_effort 优先)
// - service_tier: speed=fast → priority
// - output_config.format(json_schema)→ text.format(name 缺省、strict 默认 true)
// - store=false;include=["reasoning.encrypted_content"(+web_search sources)];parallel_tool_calls
//
// 返回 short→original 工具名映射,响应侧还原原名(对齐 buildReverseMap...)。

pub mod instructions;
pub mod messages;
pub mod reasoning;
pub mod schema;

#[cfg(test)]
mod tests;

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

use crate::convert::Result;
use crate::convert::shorten::{build_short_name_map, shorten_name_if_needed};
use crate::convert::signature::is_codex_commentary_signature_marker;
use crate::convert::system_reminder_text;
use crate::convert::tool_id::shorten_call_id;

pub use instructions::{is_gpt_upstream, strip_claude_system_for_chat};
pub use reasoning::{
    ensure_grok_reasoning_summary, is_thinking_signature_invalid, sanitize_gpt_reasoning_items,
    trim_encrypted_reasoning_items,
};

use instructions::*;
use messages::*;
use reasoning::*;
use schema::*;

/// Anthropic messages → OpenAI responses
pub fn convert_to_openai_responses(
    body: &mut Value,
    upstream_model: &str,
) -> Result<HashMap<String, String>> {
    convert_to_openai_responses_with(body, upstream_model, &[])
}

/// 带 reasoning 注册表的转换入口(HTTP 热重载快照注入;查不到不钳)
pub fn convert_to_openai_responses_with(
    body: &mut Value,
    upstream_model: &str,
    registry: &[crate::thinking::ModelCapability],
) -> Result<HashMap<String, String>> {
    // --- system → instructions / developer message ---
    // 对齐 CPA convertClaudeRequestToCodex + design 矩阵:
    // 所有 Responses 上游先 strip Claude 触发块(与 GPT/Grok 同一套 scrub);
    // GPT/Grok 再将 adapter + 白名单入 developer(省略空 instructions);
    // 其余上游将白名单直入 instructions。
    let system = body
        .get("system")
        .map_or_default(|system| system_to_instructions_text(system, upstream_model));
    let needs_adapter = needs_adapter_block(upstream_model);
    let cleaned_system = if super::is_claude_upstream(upstream_model) {
        system
    } else {
        strip_claude_system_for_gpt(&system)
    };
    let instructions = if needs_adapter {
        String::new()
    } else {
        cleaned_system.clone()
    };

    // 空 instructions 省略(对齐 CPA DeleteBytes),不发 ""
    let mut openai = json!({
        "model": upstream_model,
        "input": [],
    });
    if !instructions.is_empty() {
        openai["instructions"] = json!(instructions);
    }
    if needs_adapter {
        let adapter = if is_gpt6_astra(upstream_model) {
            GPT_6_ASTRA_ADAPTER_BLOCK
        } else if is_gpt_upstream(upstream_model) {
            GPT_CODEX_ADAPTER_BLOCK
        } else {
            GROK_ADAPTER_BLOCK
        };

        let mut developer = String::from(adapter);
        if !cleaned_system.is_empty() {
            developer.push_str("\n\n");
            developer.push_str(&cleaned_system);
        }
        openai["input"].as_array_mut().unwrap().push(json!({
            "type": "message",
            "role": "developer",
            "content": [{"type": "input_text", "text": developer}]
        }));
    }

    // --- 工具名缩短映射(对齐 buildReverseMapFromClaudeOriginalToShort) ---
    let mut tool_name_map: HashMap<String, String> = HashMap::new();
    let mut web_search_names: HashSet<String> = HashSet::new();
    // custom 工具(freeform,无 input_schema)→ Responses type:"custom",input 是字符串
    let mut custom_tool_names: HashSet<String> = HashSet::new();
    let mut names: Vec<String> = Vec::new();
    if let Some(tools) = body.get("tools").and_then(|v| v.as_array()) {
        for tool in tools {
            let tool_type = tool.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if super::is_web_search_tool_type(tool_type) {
                if let Some(n) = tool.get("name").and_then(|v| v.as_str())
                    && !n.is_empty()
                {
                    web_search_names.insert(n.to_string());
                }
                continue;
            }
            if super::is_anthropic_server_tool_type(tool_type) {
                continue;
            }
            if tool_type == "custom"
                && let Some(n) = tool.get("name").and_then(|v| v.as_str())
                && !n.is_empty()
            {
                custom_tool_names.insert(n.to_string());
            }
            if let Some(n) = tool.get("name").and_then(|v| v.as_str())
                && !n.is_empty()
            {
                names.push(n.to_string());
            }
        }
        tool_name_map = build_short_name_map(&names);
    }
    // 会话中途 tool_addition 定义名追加在 tools[] 之后(已有缩名不变),去重后重建映射
    if let Some(messages) = body.get("messages").and_then(|v| v.as_array()) {
        let mut seen: HashSet<String> = names.iter().cloned().collect();
        let mut added = false;
        for msg in messages {
            if msg.get("role").and_then(|v| v.as_str()) != Some("system") {
                continue;
            }
            for def in super::tool_addition_definitions(msg.get("content")) {
                let tool_type = def.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if super::is_web_search_tool_type(tool_type)
                    || super::is_anthropic_server_tool_type(tool_type)
                {
                    continue;
                }
                let name = def["name"].as_str().unwrap_or_default();
                if seen.insert(name.to_string()) {
                    if tool_type == "custom" {
                        custom_tool_names.insert(name.to_string());
                    }
                    names.push(name.to_string());
                    added = true;
                }
            }
        }
        if added {
            tool_name_map = build_short_name_map(&names);
        }
    }

    // --- messages → input[] ---
    if let Some(messages) = body.get("messages").and_then(|v| v.as_array()) {
        let input = openai["input"].as_array_mut().unwrap();
        convert_messages_to_input(
            messages,
            upstream_model,
            &tool_name_map,
            &custom_tool_names,
            input,
        );
    }

    // --- tools → codex tools(对齐 tools 分支) ---
    let mut has_web_search = false;
    if let Some(tools) = body.get("tools").and_then(|v| v.as_array()) {
        let (tool_items, web_search) = convert_tools(tools, upstream_model, &tool_name_map);
        has_web_search = web_search;
        openai["tools"] = Value::Array(tool_items);
    }
    // xAI 不认 additional_tools:并入顶层 tools,同名先到者优先(对齐 CPA promoteXAIAdditionalTools)
    if is_grok_upstream(upstream_model) {
        promote_additional_tools(&mut openai);
    }

    // --- tool_choice(对齐 convertClaudeToolChoiceToCodex) ---
    openai["tool_choice"] = convert_tool_choice(
        body.get("tool_choice"),
        &web_search_names,
        &tool_name_map,
        &custom_tool_names,
    );

    // --- parallel_tool_calls(默认开,disable_parallel_tool_use 关闭) ---
    let disable_parallel = body
        .get("tool_choice")
        .and_then(|tc| tc.get("disable_parallel_tool_use"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    openai["parallel_tool_calls"] = json!(!disable_parallel);

    // --- 采样参数不透传(对齐 CPA preserveXAIResponsesOutputControls:
    // claude 入站走 default 分支不 preserve。CC 的 max_tokens 常为 64000,
    // 透传 max_output_tokens 超 grok 上限会 400 触发客户端重试死循环) ---

    // --- reasoning.effort(对齐 thinking 分支;GPT-6 Astra 默认 low,其余 medium) ---
    // 保留入站 reasoning.effort,钳制到模型支持级别(对齐 codex compact.rs 沿用会话 reasoning effort)
    let default_effort = if is_gpt6_astra(upstream_model) {
        "low"
    } else {
        "medium"
    };
    let effort = crate::thinking::resolve_effort_from_body(body).unwrap_or(default_effort);
    // 固定 effort 优先(生效范围与 clamp 一致,值不钳制)
    let effort = match crate::thinking::forced_effort(upstream_model, registry) {
        Some(forced) => forced,
        None => crate::thinking::clamp_effort(effort, upstream_model, registry),
    };
    // grok 模型对齐 grok-build:reasoning.summary=concise(其余模型不设)
    openai["reasoning"] = if upstream_model.to_ascii_lowercase().contains("grok") {
        json!({"effort": effort, "summary": "concise"})
    } else {
        json!({"effort": effort})
    };

    // --- service_tier:speed/service_tier fast → priority(对齐 normalizeCodexServiceTier) ---
    let service_tier = body.get("service_tier").and_then(|v| v.as_str());
    if body.get("speed").and_then(|v| v.as_str()) == Some("fast")
        || (is_gpt_upstream(upstream_model) && matches!(service_tier, Some("fast" | "priority")))
    {
        openai["service_tier"] = json!("priority");
    }

    // --- codex 固定参数(一致) ---
    // stream 保留入站值(对齐 to_openai_chat)
    openai["stream"] = body.get("stream").unwrap_or(&json!(false)).clone();
    openai["store"] = json!(false);
    // 对齐 CPA:映射了 web_search 时追加 sources include
    openai["include"] = if has_web_search {
        json!([
            "reasoning.encrypted_content",
            "web_search_call.action.sources"
        ])
    } else {
        json!(["reasoning.encrypted_content"])
    };

    // --- output_config.format(json_schema)→ text.format ---
    // (对齐 convertClaudeRequestToCodex:name 缺省 cli_proxy_structured_output,
    //  strict 仅显式 false 时降级,schema 原样透传)
    if let Some(format) = body
        .get("output_config")
        .and_then(|v| v.get("format"))
        .filter(|f| {
            f.is_object()
                && f.get("type").and_then(|t| t.as_str()) == Some("json_schema")
                && f.get("schema").is_some_and(|s| s.is_object())
        })
    {
        let name = format
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("cli_proxy_structured_output");
        let mut strict = format.get("strict") != Some(&Value::Bool(false));
        // OpenAI strict 模式要求 declared properties 必须全部在 required 列表中(递归检查)
        // 若缺失则降级 strict=false,避免上游报 400(对齐 CPA codexSchemaMissesRequired)
        if strict && codex_schema_misses_required(&format["schema"]) {
            strict = false;
        }
        openai["text"] = json!({
            "format": {
                "type": "json_schema",
                "name": name,
                "strict": strict,
                "schema": format["schema"].clone(),
            }
        });
    }

    // --- text.verbosity(仅 GPT 目标对齐 Codex: 默认 low,压制推理发散与冗余输出) ---
    if is_gpt_upstream(upstream_model) {
        if let Some(text_obj) = openai.get_mut("text").and_then(|v| v.as_object_mut()) {
            text_obj.insert("verbosity".to_string(), json!("low"));
        } else {
            openai["text"] = json!({"verbosity": "low"});
        }
    }

    // --- stop 删除(对齐 CPA sanitizeXAIResponsesBody:responses 不支持 stop) ---
    if let Some(obj) = openai.as_object_mut() {
        obj.remove("stop");
    }

    // --- 无存活工具时三删(对齐 CPA normalizeXAIToolChoiceForTools) ---
    // tools 缺失或空数组时,tools/tool_choice/parallel_tool_calls 全部不发,
    // 否则 xAI 对无 tools 的 tool_choice 报 400
    let has_tools = openai
        .get("tools")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty());
    if !has_tools && let Some(obj) = openai.as_object_mut() {
        obj.remove("tools");
        obj.remove("tool_choice");
        obj.remove("parallel_tool_calls");
    }

    // 反向映射 short→original,响应侧还原工具名
    let reverse = super::shorten::build_reverse_map(&tool_name_map);

    *body = openai;
    Ok(reverse)
}

/// input[] 内 additional_tools 项移出,其工具并入顶层 tools(按 name 去重,先到者优先)。
fn promote_additional_tools(openai: &mut Value) {
    let Some(input) = openai["input"].as_array_mut() else {
        return;
    };
    let mut promoted: Vec<Value> = Vec::new();
    input.retain_mut(|item| {
        if item.get("type").and_then(|v| v.as_str()) != Some("additional_tools") {
            return true;
        }
        if let Some(tools) = item.get_mut("tools").and_then(|v| v.as_array_mut()) {
            promoted.append(tools);
        }
        false
    });
    if promoted.is_empty() {
        return;
    }
    if !openai["tools"].is_array() {
        openai["tools"] = json!([]);
    }
    let tools = openai["tools"].as_array_mut().unwrap();
    let mut seen: HashSet<String> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(|v| v.as_str()))
        .map(str::to_string)
        .collect();
    for tool in promoted {
        if let Some(name) = tool.get("name").and_then(|v| v.as_str())
            && !seen.insert(name.to_string())
        {
            continue;
        }
        tools.push(tool);
    }
}

/// messages → input[]:按 CPA 发射时序(tool_result → 暂存 reminder → 正文)追加到 `input`。
fn convert_messages_to_input(
    messages: &[Value],
    upstream_model: &str,
    tool_name_map: &HashMap<String, String>,
    custom_tool_names: &HashSet<String>,
    input: &mut Vec<Value>,
) {
    // custom 工具调用的 call_id 集合(tool_result 需转 custom_tool_call_output)
    let mut custom_call_ids: HashSet<String> = HashSet::new();
    // 已发射 function_call 的 call_id 集合(孤儿 tool_result 判定用)
    let mut emitted_call_ids: HashSet<String> = HashSet::new();
    let mut pending_tool_use_ids: Vec<String> = Vec::new();
    let mut pending_system_reminders: Vec<Value> = Vec::new();

    for msg in messages {
        let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");

        // role=system 消息:reminder 文本 → user message(对齐 ClaudeMessageSystemReminderText)
        // 当存在未应答 tool_use 时暂存 reminder,保持 tool 调用紧邻配对
        if role == "system" {
            if let Some(text) = system_reminder_text(msg.get("content"), upstream_model) {
                let reminder_msg = json!({
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": text}]
                });
                if !pending_tool_use_ids.is_empty() {
                    pending_system_reminders.push(reminder_msg);
                } else {
                    input.push(reminder_msg);
                }
            }
            // tool_addition 定义 → additional_tools(对齐 CPA convertClaudeSystemAdditionalTools,
            // 原位发射保 prompt cache 前缀;暂存规则同 reminder)
            let tools = system_additional_tools(msg.get("content"), upstream_model, tool_name_map);
            if !tools.is_empty() {
                let item = json!({"type": "additional_tools", "role": "developer", "tools": tools});
                if !pending_tool_use_ids.is_empty() {
                    pending_system_reminders.push(item);
                } else {
                    input.push(item);
                }
            }
            continue;
        }

        let Some(raw_content) = msg.get("content") else {
            continue;
        };
        if raw_content.is_null() {
            continue;
        }

        // user 消息按 preceding tool_use_ids 对齐 tool_result(无需重排时零克隆借用)
        let content = if role == "user" && !pending_tool_use_ids.is_empty() {
            super::message_convert::align_tool_results(raw_content, &pending_tool_use_ids)
        } else {
            std::borrow::Cow::Borrowed(raw_content)
        };
        pending_tool_use_ids.clear();

        let mut content_items: Vec<Value> = Vec::new();
        let mut out_items: Vec<Value> = Vec::new();
        // tool_result 抽出的图片/文档 parts(对齐 sub2api toolResultImageParts,
        // 追加成该消息末尾的独立 user message)
        let mut result_media_parts: Vec<Value> = Vec::new();
        let flush_message = |content_items: &mut Vec<Value>, out_items: &mut Vec<Value>| {
            if !content_items.is_empty() {
                out_items.push(json!({
                    "type": "message",
                    "role": role,
                    "content": std::mem::take(content_items)
                }));
            }
        };

        // 字符串内容(对齐 extractStandardInputTextContent:空串直接跳过)
        if let Some(s) = content.as_str() {
            if s.is_empty() {
                continue;
            }
            if !pending_system_reminders.is_empty() {
                input.extend(std::mem::take(&mut pending_system_reminders));
            }
            let item_type = if role == "assistant" {
                "output_text"
            } else {
                "input_text"
            };
            input.push(json!({
                "type": "message", "role": role, "content": vec![json!({"type": item_type, "text": s})]
            }));
            continue;
        }

        let Some(parts) = content.as_array() else {
            continue;
        };

        let mut tool_result_items: Vec<Value> = Vec::new();

        for part in parts {
            let ptype = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match ptype {
                "text" => {
                    if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                        let item_type = if role == "assistant" {
                            "output_text"
                        } else {
                            "input_text"
                        };
                        content_items.push(json!({"type": item_type, "text": t}));
                    }
                }
                "thinking" => {
                    // GPT/Codex/Grok 仅回放可识别的加密信封；无签名明文不进入请求
                    // (对齐 reasoning replay 缓存只认 encrypted_content,明文 reasoning
                    // 无法回放会导致 grok 多轮丢失决策记忆陷入工具调用死循环)。
                    // 其余 Responses 上游保留既有明文 reasoning 回放。
                    if role == "assistant" {
                        let sig = part.get("signature").and_then(|v| v.as_str());
                        // 对齐 CPA 531721bf:commentary marker → phase:commentary message
                        if matches!(sig, Some(s) if is_codex_commentary_signature_marker(s)) {
                            if let Some(t) = part.get("thinking").and_then(|v| v.as_str())
                                && !t.is_empty()
                            {
                                flush_message(&mut content_items, &mut out_items);
                                out_items.push(json!({
                                    "type": "message",
                                    "role": "assistant",
                                    "phase": "commentary",
                                    "content": [{"type": "output_text", "text": t}],
                                }));
                            }
                        } else if matches!(sig, Some(s) if !s.trim().is_empty()) {
                            if let Some(good) = gpt_compatible_signature(sig, upstream_model) {
                                flush_message(&mut content_items, &mut out_items);
                                let mut reasoning = json!({
                                    "type": "reasoning",
                                    "content": null,
                                    "encrypted_content": good
                                });
                                if is_gpt_upstream(upstream_model) {
                                    reasoning["summary"] = json!([]);
                                }
                                out_items.push(reasoning);
                            }
                        } else if !is_gpt_upstream(upstream_model)
                            && !upstream_model.to_ascii_lowercase().contains("grok")
                            && let Some(t) = part.get("thinking").and_then(|v| v.as_str())
                            && !t.trim().is_empty()
                        {
                            flush_message(&mut content_items, &mut out_items);
                            out_items.push(json!({
                                "type": "reasoning",
                                "content": t
                            }));
                        }
                    }
                }
                "redacted_thinking" => {
                    // Claude→Codex 请求侧丢弃(对齐 CPA codex_claude_request 无此分支)
                }
                "image" => {
                    if let Some(img) = image_to_input_image(part) {
                        content_items.push(img);
                    }
                }
                "document" | "container_upload" => {
                    if let Some(doc) = document_to_input_file(part) {
                        content_items.push(doc);
                    }
                }
                "tool_use" => {
                    flush_message(&mut content_items, &mut out_items);
                    let id = part.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    if !id.is_empty() {
                        pending_tool_use_ids.push(id.to_string());
                    }
                    let name = part.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let short_name = if let Some(s) = tool_name_map.get(name) {
                        s.clone()
                    } else {
                        shorten_name_if_needed(name)
                    };
                    let is_custom = custom_tool_names.contains(name);
                    let short_id = shorten_call_id(id);
                    emitted_call_ids.insert(short_id.clone());
                    if is_custom {
                        // custom 工具:Claude tool_use.input 是 {"input": str} 对象,
                        // 解包回字符串,发 custom_tool_call(对齐转换 custom 分支)
                        custom_call_ids.insert(short_id.clone());
                        let input_str = unwrap_custom_tool_input(part.get("input"));
                        out_items.push(json!({
                            "type": "custom_tool_call",
                            "call_id": short_id,
                            "name": short_name,
                            "input": input_str
                        }));
                    } else {
                        let args = match part.get("input") {
                            Some(Value::Null) | None => "{}".to_string(),
                            Some(Value::String(s)) if s.trim().is_empty() => "{}".to_string(),
                            Some(Value::String(s)) => s.clone(),
                            Some(input) => input.to_string(),
                        };
                        out_items.push(json!({
                            "type": "function_call",
                            "call_id": short_id,
                            "name": short_name,
                            "arguments": args
                        }));
                    }
                }
                "tool_result" => {
                    let call_id = part
                        .get("tool_use_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let (output, media) =
                        tool_result_output(part.get("content").unwrap_or(&json!("")));
                    result_media_parts.extend(media);
                    let short_id = shorten_call_id(call_id);
                    if custom_call_ids.contains(&short_id) {
                        tool_result_items.push(json!({
                            "type": "custom_tool_call_output",
                            "call_id": short_id,
                            "output": output
                        }));
                    } else if !emitted_call_ids.contains(&short_id) {
                        // 孤儿 output(无配对 function_call)不发,转 user text
                        // (对齐 CPA 8c984672 appendStandaloneResponsesToolOutputAsUser)
                        if let Some(item) = orphan_tool_output_as_user(part.get("content")) {
                            tool_result_items.push(item);
                        }
                    } else {
                        tool_result_items.push(json!({
                            "type": "function_call_output",
                            "call_id": short_id,
                            "output": output
                        }));
                    }
                }
                _ => {}
            }
        }
        flush_message(&mut content_items, &mut out_items);
        // 抽出的 tool_result 图片/文档 → 该消息末尾独立 user message
        if !result_media_parts.is_empty() {
            out_items.push(json!({
                "type": "message",
                "role": "user",
                "content": result_media_parts
            }));
        }

        // 发射时序对齐 CPA: tool_result 先发 -> pending reminders -> 正文 out_items
        if !tool_result_items.is_empty() {
            input.extend(tool_result_items);
        }
        if !pending_system_reminders.is_empty() {
            input.extend(std::mem::take(&mut pending_system_reminders));
        }
        input.extend(out_items);
    }

    // EOF flush: 残余 reminder 照发
    if !pending_system_reminders.is_empty() {
        input.extend(pending_system_reminders);
    }
}

/// tools → codex tools(web_search 映射、custom 保留、function 名称缩短与 parameters 归一)。
/// 返回 (工具项, 是否映射了 web_search)。
fn convert_tools(
    tools: &[Value],
    upstream_model: &str,
    tool_name_map: &HashMap<String, String>,
) -> (Vec<Value>, bool) {
    let mut has_web_search = false;
    let mut tool_items: Vec<Value> = Vec::new();
    for tool in tools {
        let tool_type = tool.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if !super::is_web_search_tool_type(tool_type)
            && super::is_anthropic_server_tool_type(tool_type)
        {
            continue;
        }
        let (item, web_search) = convert_one_tool(tool, upstream_model, tool_name_map);
        has_web_search |= web_search;
        tool_items.push(item);
    }
    (tool_items, has_web_search)
}

/// 单个 Claude 工具 → codex 工具项。返回 (工具项, 是否 web_search)。
fn convert_one_tool(
    tool: &Value,
    upstream_model: &str,
    tool_name_map: &HashMap<String, String>,
) -> (Value, bool) {
    let tool_type = tool.get("type").and_then(|v| v.as_str()).unwrap_or("");
    // web search 工具特殊映射(对齐 convertClaudeWebSearchToolToCodex)
    if super::is_web_search_tool_type(tool_type) {
        let mut ws = json!({"type": "web_search"});
        // 对齐 grok-build xai-grok-sampling-types tool_overrides::to_tool_entry:
        // xAI filters 域过滤键为 excluded_domains(OpenAI 官方为 blocked_domains);
        // 两者互斥,并存时按 allowed 优先(与上游 validate 报错一致)
        if let Some(domains) = tool.get("allowed_domains").and_then(|v| v.as_array()) {
            ws["filters"] = json!({"allowed_domains": domains});
        } else if let Some(domains) = tool.get("blocked_domains").and_then(|v| v.as_array()) {
            let key = if is_grok_upstream(upstream_model) {
                "excluded_domains"
            } else {
                "blocked_domains"
            };
            ws["filters"] = json!({key: domains});
        }
        if let Some(loc) = tool.get("user_location")
            && loc.is_object()
        {
            ws["user_location"] = loc.clone();
        }
        return (ws, true);
    }

    // 直接构造目标 Map,跳过待剥离字段,避免把大体积 input_schema 先深克隆再删除
    let Some(src) = tool.as_object() else {
        return (tool.clone(), false);
    };
    let mut obj = serde_json::Map::new();
    for (k, v) in src {
        if matches!(
            k.as_str(),
            "input_schema" | "cache_control" | "defer_loading"
        ) {
            continue;
        }
        obj.insert(k.clone(), v.clone());
    }
    // 名称缩短(custom 与 function 共用,与 custom_tool_call / tool_choice 保持一致)
    if let Some(orig) = tool.get("name").and_then(|v| v.as_str()) {
        let short = if let Some(s) = tool_name_map.get(orig) {
            s.clone()
        } else {
            shorten_name_if_needed(orig)
        };
        if short != orig {
            obj.insert("name".to_string(), json!(short));
        }
    }
    if tool_type == "custom" {
        // custom 工具保留 type,不套 input_schema(对齐转换 custom 分支)
        return (Value::Object(obj), false);
    }
    if obj.get("type").and_then(|v| v.as_str()) != Some("function") {
        obj.insert("type".to_string(), json!("function"));
    }
    // input_schema → parameters(直接借用原 schema,免外层克隆)
    let schema = tool.get("input_schema").unwrap_or(&Value::Null);
    let mut params = normalize_tool_parameters(schema);
    simplify_pure_const_unions(&mut params);
    if let Some(po) = params.as_object_mut() {
        po.remove("$schema");
    }
    obj.insert("parameters".to_string(), params);
    if obj.get("strict") != Some(&json!(false)) {
        obj.insert("strict".to_string(), json!(false));
    }
    (Value::Object(obj), false)
}

/// role=system 内 tool_addition 定义 → additional_tools.tools(同 convert_one_tool 转换;
/// 跳过 web_search;同消息内同名后者替换前者)
fn system_additional_tools(
    content: Option<&Value>,
    upstream_model: &str,
    tool_name_map: &HashMap<String, String>,
) -> Vec<Value> {
    let mut names: Vec<&str> = Vec::new();
    let mut items: Vec<Value> = Vec::new();
    for def in super::tool_addition_definitions(content) {
        let tool_type = def.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if super::is_web_search_tool_type(tool_type)
            || super::is_anthropic_server_tool_type(tool_type)
        {
            continue;
        }
        let name = def["name"].as_str().unwrap_or_default();
        let (item, _) = convert_one_tool(def, upstream_model, tool_name_map);
        if let Some(idx) = names.iter().position(|n| *n == name) {
            items[idx] = item;
        } else {
            names.push(name);
            items.push(item);
        }
    }
    items
}

/// tool_choice → codex tool_choice;命名工具未声明降级 auto。
fn convert_tool_choice(
    tool_choice: Option<&Value>,
    web_search_names: &HashSet<String>,
    tool_name_map: &HashMap<String, String>,
    custom_tool_names: &HashSet<String>,
) -> Value {
    match tool_choice {
        None | Some(Value::Null) => json!("auto"),
        Some(tc) => {
            let ty = tc
                .get("type")
                .and_then(|v| v.as_str())
                .or_else(|| tc.as_str())
                .unwrap_or("");
            match ty {
                "auto" | "" => json!("auto"),
                "any" => json!("required"),
                "none" => json!("none"),
                "tool" => {
                    let name = tc.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    if web_search_names.contains(name) {
                        json!({"type": "web_search"})
                    } else if !tool_name_map.contains_key(name) {
                        // 命名工具未声明 → 降级 auto(对齐 chat 侧 declared 校验;
                        // sub2api responses 侧无该校验,这里补同一语义)
                        json!("auto")
                    } else {
                        // 已校验声明:map 必有非空 short,不再判空
                        let short = tool_name_map.get(name).cloned().unwrap();
                        if custom_tool_names.contains(name) {
                            json!({"type": "custom", "name": short})
                        } else {
                            json!({"type": "function", "name": short})
                        }
                    }
                }
                _ => json!("auto"),
            }
        }
    }
}
