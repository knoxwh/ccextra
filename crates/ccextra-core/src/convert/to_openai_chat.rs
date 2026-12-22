// Anthropic → OpenAI chat/completions 转换
//
// 参考转换语义:字段映射完整不丢字段(参考实现的 Standard 中间层有损:
// cache_control/image 丢失,故不采用)。
//
// 主要映射:
// - system → messages[0] {role: system|developer}
// - thinking.budget_tokens → reasoning_effort
// - content 块逐项转换:thinking→reasoning_content, image→data URL,
//   tool_use→tool_calls, tool_result→role=tool(+name 来自 tool_use;tool_result 先发保相邻,
//   文本 "\n\n" join 留 tool 消息;内嵌 image 抽出到随后 user 消息 parts)
// - tools input_schema → parameters
// - tool_choice 映射
// - stop_sequences → stop

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::signature::is_codex_commentary_signature_marker;
use super::{ConvertError, Result};

/// Anthropic messages → OpenAI chat/completions
///
/// 对齐 顶层键序、system 数组形态、messages 内 role=system 提取、user 透传。
/// 差异:content 字符串保持数组(采用跨协议形态归一化,解决客户端跨轮
/// 数组/字符串漂移,见 convert_message 注释)。
pub fn convert_to_openai_chat(body: &mut Value, upstream_model: &str) -> Result<()> {
    convert_to_openai_chat_with(body, upstream_model, &[])
}

/// 带 reasoning 注册表的转换入口(HTTP 热重载快照注入;查不到不钳)
pub fn convert_to_openai_chat_with(
    body: &mut Value,
    upstream_model: &str,
    registry: &[crate::thinking::ModelCapability],
) -> Result<()> {
    let mut openai = serde_json::Map::new();

    // 对齐 顶层键序:model,max_tokens|max_completion_tokens,temperature/top_p,stop,stream,
    // reasoning_effort,messages,tools,tool_choice,user
    openai.insert("model".into(), json!(upstream_model));
    // thinking → reasoning_effort(legacy budget 优先;无 budget 时读取顶层 output_config)
    // 发出的 effort 仍可钳制;采样能力按源意图判定(disabled→none 被钳高时不误关 temperature)。
    let source_effort = crate::thinking::resolve_effort_from_body(body);
    let reasoning_effort = source_effort.map(|effort| {
        // 对齐 CPA kimi ModeNone:直接走 disabled 形状,不过 clampLevel
        // (clamp 会把 none 钳到最近支持级别,违背显式禁用语义)
        if effort == "none" && is_kimi_upstream_model(upstream_model) {
            effort
        } else {
            // 固定 effort 优先(生效范围与 clamp 一致,值不钳制)
            match crate::thinking::forced_effort(upstream_model, registry) {
                Some(forced) => forced,
                None => crate::thinking::clamp_effort(effort, upstream_model, registry),
            }
        }
    });
    let sampling_effort = if source_effort == Some("none") {
        "none"
    } else {
        reasoning_effort.unwrap_or("")
    };
    let capabilities = openai_chat_capabilities(upstream_model, sampling_effort);

    // max_tokens 透传;o/GPT-5/Astra 改发 max_completion_tokens
    if let Some(val) = body.get("max_tokens") {
        let key = if capabilities.use_max_completion_tokens {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        openai.insert(key.into(), val.clone());
    }
    // 对齐:temperature 与 top_p 互斥,top_p 仅在无 temperature 时发
    if capabilities.supports_temperature {
        if let Some(val) = body.get("temperature") {
            openai.insert("temperature".into(), val.clone());
        } else if capabilities.supports_top_p
            && let Some(val) = body.get("top_p")
        {
            openai.insert("top_p".into(), val.clone());
        }
    } else if capabilities.supports_top_p
        && let Some(val) = body.get("top_p")
    {
        openai.insert("top_p".into(), val.clone());
    }
    // stop_sequences → stop(单元素发字符串,一致)
    if let Some(seqs) = body.get("stop_sequences").and_then(|v| v.as_array()) {
        let stops: Vec<&str> = seqs.iter().filter_map(|s| s.as_str()).collect();
        if stops.len() == 1 {
            openai.insert("stop".into(), json!(stops[0]));
        } else if !stops.is_empty() {
            openai.insert("stop".into(), json!(stops));
        }
    }
    openai.insert(
        "stream".into(),
        body.get("stream").unwrap_or(&json!(false)).clone(),
    );

    if let Some(effort) = reasoning_effort {
        if is_kimi_upstream_model(upstream_model) {
            // 对齐 CPA kimi Applier:reasoning_effort 换写 thinking.type/effort
            apply_kimi_thinking_shape(&mut openai, reasoning_effort);
        } else {
            openai.insert("reasoning_effort".into(), json!(effort));
        }
    }
    // 对齐 CPA normalizeKimiTemperature:K2.8 禁用思考仅收 0.6,启用/默认仅收 1.0,
    // 其余删 temperature 交上游默认,防 400(须在 thinking 写回之后)
    if is_kimi_upstream_model(upstream_model) {
        normalize_kimi_temperature(&mut openai);
    }

    let mut messages: Vec<Value> = Vec::new();
    // 会话中途 role=system 内 tool_addition 定义(按出现顺序)
    let mut mid_conversation_tool_defs: Vec<Value> = Vec::new();

    // System → messages[0](清洗 Claude 触发块,逐块剥离计费归属、非 Claude 目标身份声明与空白,输出 text 数组,一致)
    if let Some(system) = body.get("system") {
        let mut items: Vec<Value> = Vec::new();
        match system {
            Value::String(s) => {
                if let Some(cleaned) = super::sanitize_system_text(s, upstream_model) {
                    items.push(json!({"type": "text", "text": cleaned}));
                }
            }
            Value::Array(blocks) => {
                for b in blocks {
                    if let Some(t) = b.get("text").and_then(|v| v.as_str())
                        && let Some(cleaned) = super::sanitize_system_text(t, upstream_model)
                    {
                        items.push(json!({"type": "text", "text": cleaned}));
                    }
                }
            }
            _ => return Err(ConvertError::InvalidType("system".into())),
        }
        if !items.is_empty() {
            let role = if capabilities.use_developer_role {
                "developer"
            } else {
                "system"
            };
            messages.push(json!({"role": role, "content": items}));
        }
    }

    // Messages 逐条转换
    if let Some(mut message_arr) = body
        .get_mut("messages")
        .and_then(|v| v.as_array_mut())
        .map(std::mem::take)
    {
        let mut pending_tool_use_ids: Vec<String> = Vec::new();
        let mut pending_system_reminders: Vec<Value> = Vec::new();
        // 对齐 CPA toolNameByID:tool_result 回填 name
        let mut tool_name_by_id: HashMap<String, String> = HashMap::new();

        for msg in &mut message_arr {
            let content = msg
                .get_mut("content")
                .map(std::mem::take)
                .unwrap_or_else(|| Value::String(String::new()));
            let role = msg
                .get("role")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ConvertError::MissingField("role".into()))?;

            // messages 内 role=system:提取文本包 <system-reminder> 转 user
            // 当存在未应答 tool_use 时暂存 reminder,保持 tool 调用紧邻配对
            if role == "system" {
                // tool_addition 定义收集,后续并入 tools[](对齐 CPA midConversationToolDefs)
                mid_conversation_tool_defs.extend(
                    super::tool_addition_definitions(Some(&content))
                        .into_iter()
                        .cloned(),
                );
                if let Some(reminder) = super::system_reminder_text(Some(&content), upstream_model)
                {
                    let reminder_msg = json!({
                        "role": "user",
                        "content": [{"type": "text", "text": reminder}]
                    });
                    if !pending_tool_use_ids.is_empty() {
                        pending_system_reminders.push(reminder_msg);
                    } else {
                        messages.push(reminder_msg);
                    }
                }
                continue;
            }

            // user 消息按 preceding tool_use_ids 对齐 tool_result
            let content = if role == "user" && !pending_tool_use_ids.is_empty() {
                super::message_convert::align_tool_results(&content, &pending_tool_use_ids)
            } else {
                std::borrow::Cow::Borrowed(&content)
            };
            let preceding_tool_calls_pending = !pending_tool_use_ids.is_empty();
            pending_tool_use_ids.clear();

            let (tool_results, main_msg, new_tool_use_ids) =
                convert_message_parts(role, &content, &mut tool_name_by_id)?;
            pending_tool_use_ids.extend(new_tool_use_ids);

            // 若前序有 pending tool call 且本条未回 tool_result,先 flush 暂存 reminder
            if preceding_tool_calls_pending
                && tool_results.is_empty()
                && !pending_system_reminders.is_empty()
            {
                messages.extend(std::mem::take(&mut pending_system_reminders));
            }

            // OpenAI 要求: tool 消息必须紧跟带 tool_calls 的 assistant 消息。
            // 顺序: tool_results -> 暂存 reminders -> 正文
            messages.extend(tool_results);
            if !pending_system_reminders.is_empty() {
                messages.extend(std::mem::take(&mut pending_system_reminders));
            }
            if let Some(m) = main_msg {
                messages.push(m);
            }
        }

        // EOF flush:残余 reminder 照发
        if !pending_system_reminders.is_empty() {
            messages.extend(pending_system_reminders);
        }

        // 对齐 CPA AlignOpenAIToolCallMessages:按 tool_call_id 把 tool 收到
        // 对应 assistant.tool_calls 紧后;歧义/孤儿/不完整不动。
        messages = align_openai_tool_call_messages(messages);
    }

    // 对齐 键序:messages 在 tools 之前
    openai.insert("messages".into(), Value::Array(messages));

    // Tools: input_schema → parameters
    // 存活工具名集合,供 tool_choice declared 校验:命名 choice 只有在指向
    // 已声明工具时保留(对齐 sub2api convertAnthropicToolChoiceToChat 的
    // declared 集合语义)。无存活工具时不写 tools 字段(对齐 sub2api
    // `len(out.Tools) > 0` 才处理)。
    let mut declared_tools: HashSet<String> = HashSet::new();
    let mut openai_tools: Vec<Value> = Vec::new();
    let mut tool_index_by_name: HashMap<String, usize> = HashMap::new();
    if let Some(mut tools) = body
        .get_mut("tools")
        .and_then(|v| v.as_array_mut())
        .map(std::mem::take)
    {
        for tool in &mut tools {
            let Some(fn_obj) = convert_chat_tool(tool) else {
                continue;
            };
            let name = tool.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if !name.is_empty() {
                declared_tools.insert(name.to_string());
                tool_index_by_name.insert(name.to_string(), openai_tools.len());
            }
            openai_tools.push(fn_obj);
        }
    }
    // tool_addition 定义并入 tools[]:同名原地替换,否则追加(对齐 CPA 12d97cfe)
    for def in &mut mid_conversation_tool_defs {
        let Some(fn_obj) = convert_chat_tool(def) else {
            continue;
        };
        let name = def["name"].as_str().unwrap_or_default();
        declared_tools.insert(name.to_string());
        if let Some(&idx) = tool_index_by_name.get(name) {
            openai_tools[idx] = fn_obj;
        } else {
            tool_index_by_name.insert(name.to_string(), openai_tools.len());
            openai_tools.push(fn_obj);
        }
    }
    if !openai_tools.is_empty() {
        openai.insert("tools".into(), Value::Array(openai_tools));
    }

    // tool_choice 映射(仅当有存活工具时处理,对齐 sub2api 请求侧入口判断)
    if !declared_tools.is_empty()
        && let Some(tc) = body.get("tool_choice")
        && let Some(choice) = convert_tool_choice(tc, &declared_tools)
    {
        openai.insert("tool_choice".into(), choice);
    }

    // disable_parallel_tool_use → parallel_tool_calls: false
    // (对齐 CPA 49eec664;Responses 路径已有同语义。不依赖工具存活,
    // tool_choice 存在且显式关闭时即写入,OpenAI 默认开无需写 true)
    if body
        .get("tool_choice")
        .and_then(|tc| tc.get("disable_parallel_tool_use"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        openai.insert("parallel_tool_calls".into(), json!(false));
    }

    // user 参数透传(一致)
    if let Some(user) = body.get("user") {
        openai.insert("user".into(), user.clone());
    }

    // 对齐 SetBoolIfDifferent(stream_options.include_usage, true):
    // 强制上游在流尾发 usage chunk。kimi/moonshot 等上游未开启时全程无
    // usage,响应 usage 全 0,客户端 ccstatusline 无 context 显示。
    // 仅流式注入:非流请求带 stream_options 部分上游可能拒绝。
    if body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        openai.insert("stream_options".into(), json!({"include_usage": true}));
    }

    *body = Value::Object(openai);
    Ok(())
}

/// 对齐 new-api GetOpenAIChatCapabilities。
/// 未识别模型保留参数;后续 GPT 代际不自动继承现有限制。
struct OpenAiChatCapabilities {
    use_max_completion_tokens: bool,
    use_developer_role: bool,
    supports_temperature: bool,
    supports_top_p: bool,
}

fn openai_chat_capabilities(model_name: &str, reasoning_effort: &str) -> OpenAiChatCapabilities {
    let mut capabilities = OpenAiChatCapabilities {
        use_max_completion_tokens: false,
        use_developer_role: false,
        supports_temperature: true,
        supports_top_p: true,
    };
    if is_openai_reasoning_o_model(model_name) {
        capabilities.use_max_completion_tokens = true;
        capabilities.use_developer_role =
            !model_name.starts_with("o1-mini") && !model_name.starts_with("o1-preview");
        capabilities.supports_temperature = false;
        return capabilities;
    }

    let is_gpt5_model = is_openai_gpt5_model(model_name);
    if !is_gpt5_model && !is_openai_model_snapshot(model_name, "gpt-6-astra") {
        return capabilities;
    }
    capabilities.use_max_completion_tokens = true;
    capabilities.use_developer_role = true;

    // 标准 GPT-5.1/5.2/5.4 在无 reasoning 时支持采样。
    // 命名变体(pro/codex/chat-latest)不继承。Astra 永不支持采样。
    let supports_sampling = is_gpt5_model
        && (reasoning_effort.is_empty() || reasoning_effort == "none")
        && ["gpt-5.1", "gpt-5.2", "gpt-5.4"]
            .iter()
            .any(|base| is_openai_model_snapshot(model_name, base));
    capabilities.supports_temperature = supports_sampling;
    capabilities.supports_top_p = supports_sampling;
    capabilities
}

fn is_openai_reasoning_o_model(model_name: &str) -> bool {
    model_name.starts_with("o1") || model_name.starts_with("o3") || model_name.starts_with("o4")
}

fn is_openai_gpt5_model(model_name: &str) -> bool {
    model_name == "gpt-5" || model_name.starts_with("gpt-5-") || model_name.starts_with("gpt-5.")
}

fn is_openai_model_snapshot(model_name: &str, base_model: &str) -> bool {
    if model_name == base_model {
        return true;
    }
    let Some(rest) = model_name.strip_prefix(base_model) else {
        return false;
    };
    rest.strip_prefix('-').is_some_and(is_date_only)
}

/// Kimi 上游识别(对齐 signature_provider_from_model_name 的 kimi 判定,
/// 中转站常用 moonshot/k2 前缀命名)。
fn is_kimi_upstream_model(model_name: &str) -> bool {
    let lower = model_name.trim().to_ascii_lowercase();
    lower.contains("kimi")
        || lower.contains("moonshot")
        || lower.starts_with("k2")
        || lower.starts_with("k3")
}

/// Kimi thinking 写回(对齐 CPA internal/thinking/provider/kimi):
/// enabled → 删 reasoning_effort、thinking.type="enabled" + thinking.effort;
/// disabled → 删 thinking 对象与 reasoning_effort、thinking.type="disabled";
/// 无 thinking(None/禁用)→ 原样。
fn apply_kimi_thinking_shape(
    openai: &mut serde_json::Map<String, Value>,
    reasoning_effort: Option<&str>,
) {
    let Some(effort) = reasoning_effort else {
        return;
    };
    openai.remove("reasoning_effort");
    if effort == "none" {
        openai.insert("thinking".into(), json!({"type": "disabled"}));
    } else {
        openai.insert(
            "thinking".into(),
            json!({"type": "enabled", "effort": effort}),
        );
    }
}

/// Kimi temperature 守卫(对齐 CPA normalizeKimiTemperature):
/// 无 temperature 原样;thinking.type=disabled 仅收 0.6,否则删;
/// 默认/enabled 仅收 1.0,否则删。
fn normalize_kimi_temperature(openai: &mut serde_json::Map<String, Value>) {
    let Some(temp) = openai.get("temperature").and_then(|v| v.as_f64()) else {
        return;
    };
    let disabled = openai
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(|v| v.as_str())
        .is_some_and(|t| t.eq_ignore_ascii_case("disabled"));
    let keep = if disabled { temp == 0.6 } else { temp == 1.0 };
    if !keep {
        openai.remove("temperature");
    }
}

/// 百炼 `tool_stream` 支持族:Qwen / GLM(文档:非 OpenAI 标准,仅 stream=true 时可选;
/// 默认 false)。kimi/doubao 等不支持,出站应剥掉。
fn keeps_bailian_tool_stream(model_name: &str) -> bool {
    let lower = model_name.trim().to_ascii_lowercase();
    lower.contains("qwen") || lower.contains("glm")
}

/// payload 覆盖之后再跑一遍 OpenAI Chat 出站守卫。
///
/// - kimi:再跑 `normalize_kimi_temperature`(防 payload 写回非法 temperature)
/// - 非 qwen/glm:剥 `tool_stream`(百炼文档仅 Qwen/GLM 支持;其它上游可能拒未知键)
/// - 需要 `max_completion_tokens` 的模型:把 payload 的 `max_tokens` 迁过去
///   (语义对齐 CPA `NormalizeOpenAIMaxTokens`;双字段并存时以 payload 的
///   `max_tokens` 为准覆盖 MCT,因为本函数专跑在 overrides 之后)
///
/// 不做 kimi thinking replay:账本只挂 `protocol:claude` 直通(Claude Code 剥签
/// 场景)。`openai_chat` 走 `reasoning_content` 往返,空签门禁保持 convert 现状。
pub fn sanitize_openai_chat_after_payload(body: &mut Value, upstream_model: &str) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if is_kimi_upstream_model(upstream_model) {
        normalize_kimi_temperature(obj);
    }
    if !keeps_bailian_tool_stream(upstream_model) {
        obj.remove("tool_stream");
    }
    // sampling_effort 只影响 temperature 能力,与 MCT 键选择无关;传空即可。
    let use_mct = openai_chat_capabilities(upstream_model, "").use_max_completion_tokens;
    normalize_openai_chat_max_tokens(obj, use_mct);
}

/// 对齐 CPA `NormalizeOpenAIMaxTokens`;payload 后以 `max_tokens` 覆盖 MCT。
fn normalize_openai_chat_max_tokens(
    openai: &mut serde_json::Map<String, Value>,
    use_max_completion_tokens: bool,
) {
    let has_max_tokens = openai.contains_key("max_tokens");
    let has_mct = openai.contains_key("max_completion_tokens");
    if !has_max_tokens && !has_mct {
        return;
    }
    if use_max_completion_tokens {
        if has_max_tokens && let Some(val) = openai.remove("max_tokens") {
            openai.insert("max_completion_tokens".into(), val);
        }
    } else if has_mct {
        if has_max_tokens {
            openai.remove("max_completion_tokens");
        } else if let Some(val) = openai.remove("max_completion_tokens") {
            openai.insert("max_tokens".into(), val);
        }
    }
}

fn is_date_only(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    if !bytes[0..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return false;
    }
    let year: i32 = s[0..4].parse().unwrap_or(0);
    let month: u8 = s[5..7].parse().unwrap_or(0);
    let day: u8 = s[8..10].parse().unwrap_or(0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => return false,
    };
    day >= 1 && day <= max_day
}

/// 对齐 CPA `shouldMapClaudeThinkingToGPTReasoning` 默认路径。
///
/// 无/空签名过(同链路 chat 历史按设计无签)。有签名只认 GPT Fernet
/// 形状(`gAAAA` 前缀,CPA `InspectGPTReasoningSignature` 的廉价判别)。
/// 过门回放 thinking 正文;签名本身不进 Chat Completions。
/// 不抄 responses 的 grok 任意放行,也不抄 CPA compat。
fn should_map_thinking_to_reasoning(part: &Value) -> bool {
    let sig = part
        .get("signature")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    sig.is_empty() || sig.starts_with("gAAAA")
}

/// 对齐 CPA `AlignOpenAIToolCallMessages`:把完整且无歧义的 tool 结果消息
/// 重排到对应 `assistant.tool_calls` 紧后;相对序保留。
/// 歧义(重复 id)/孤儿/不完整/因果颠倒 → 整组不动。
pub(crate) fn align_openai_tool_call_messages(messages: Vec<Value>) -> Vec<Value> {
    if messages.len() <= 1 {
        return messages;
    }

    struct AssistantRecord {
        msg_index: usize,
        call_ids: Vec<String>,
        has_invalid_or_empty_id: bool,
    }

    let mut assistants: Vec<AssistantRecord> = Vec::new();
    let mut assistant_by_call_id: HashMap<String, usize> = HashMap::new();
    let mut ambiguous_call_ids: HashSet<String> = HashSet::new();
    let mut tool_msg_indices_by_call_id: HashMap<String, Vec<usize>> = HashMap::new();

    for (i, msg) in messages.iter().enumerate() {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
        match role {
            "assistant" => {
                let Some(tool_calls) = msg.get("tool_calls").and_then(|v| v.as_array()) else {
                    continue;
                };
                if tool_calls.is_empty() {
                    continue;
                }
                let mut call_ids = Vec::new();
                let mut has_empty = false;
                for tc in tool_calls {
                    let call_id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    if call_id.is_empty() {
                        ambiguous_call_ids.insert(String::new());
                        has_empty = true;
                        continue;
                    }
                    if assistant_by_call_id.contains_key(call_id) {
                        ambiguous_call_ids.insert(call_id.to_string());
                    }
                    assistant_by_call_id.insert(call_id.to_string(), i);
                    call_ids.push(call_id.to_string());
                }
                if !call_ids.is_empty() || has_empty {
                    assistants.push(AssistantRecord {
                        msg_index: i,
                        call_ids,
                        has_invalid_or_empty_id: has_empty,
                    });
                }
            }
            "tool" => {
                let call_id = msg
                    .get("tool_call_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if call_id.is_empty() {
                    ambiguous_call_ids.insert(String::new());
                } else {
                    let indices = tool_msg_indices_by_call_id
                        .entry(call_id.to_string())
                        .or_default();
                    indices.push(i);
                    if indices.len() > 1 {
                        ambiguous_call_ids.insert(call_id.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    if assistants.is_empty() {
        return messages;
    }

    struct ReorderGroup {
        assistant_index: usize,
        tool_indices: Vec<usize>,
    }

    let mut groups: Vec<ReorderGroup> = Vec::new();
    let mut needs_reorder = false;

    for ast in &assistants {
        if ast.has_invalid_or_empty_id {
            continue;
        }
        let mut is_eligible = true;
        let mut matched_tool_indices: Vec<usize> = Vec::with_capacity(ast.call_ids.len());

        for call_id in &ast.call_ids {
            if ambiguous_call_ids.contains(call_id) {
                is_eligible = false;
                break;
            }
            let Some(indices) = tool_msg_indices_by_call_id.get(call_id) else {
                is_eligible = false;
                break;
            };
            if indices.len() != 1 {
                is_eligible = false;
                break;
            }
            let tool_idx = indices[0];
            if tool_idx <= ast.msg_index {
                // 因果颠倒:tool 结果在 assistant 之前
                is_eligible = false;
                break;
            }
            matched_tool_indices.push(tool_idx);
        }

        if !is_eligible {
            continue;
        }

        matched_tool_indices.sort_unstable();

        let already_adjacent = matched_tool_indices
            .iter()
            .enumerate()
            .all(|(offset, &tool_idx)| tool_idx == ast.msg_index + offset + 1);

        if !already_adjacent {
            needs_reorder = true;
            groups.push(ReorderGroup {
                assistant_index: ast.msg_index,
                tool_indices: matched_tool_indices,
            });
        }
    }

    if !needs_reorder {
        return messages;
    }

    let mut moved_tool_indices: HashSet<usize> = HashSet::new();
    let mut tools_to_insert: HashMap<usize, Vec<Value>> = HashMap::new();

    for g in &groups {
        let mut tool_list = Vec::with_capacity(g.tool_indices.len());
        for &idx in &g.tool_indices {
            moved_tool_indices.insert(idx);
            tool_list.push(messages[idx].clone());
        }
        tools_to_insert.insert(g.assistant_index, tool_list);
    }

    let mut reordered = Vec::with_capacity(messages.len());
    for (i, msg) in messages.into_iter().enumerate() {
        if moved_tool_indices.contains(&i) {
            continue;
        }
        reordered.push(msg);
        if let Some(tools) = tools_to_insert.remove(&i) {
            reordered.extend(tools);
        }
    }

    reordered
}

/// 转换单条消息的内容部件
/// 返回: (展开的 tool_result 消息列表, 汇总后的主要消息, 本条消息产生的 tool_use ID 列表)
fn convert_message_parts(
    role: &str,
    content: &Value,
    tool_name_by_id: &mut HashMap<String, String>,
) -> Result<(Vec<Value>, Option<Value>, Vec<String>)> {
    if let Some(s) = content.as_str() {
        if s.is_empty() {
            return Ok((Vec::new(), None, Vec::new()));
        }
        return Ok((
            Vec::new(),
            Some(json!({"role": role, "content": [{"type": "text", "text": s}]})),
            Vec::new(),
        ));
    }

    if content.is_null() {
        return Ok((Vec::new(), None, Vec::new()));
    }

    let Some(parts) = content.as_array() else {
        return Err(ConvertError::InvalidType("content".into()));
    };

    let mut content_items: Vec<Value> = Vec::new();
    let mut reasoning_parts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut tool_results: Vec<Value> = Vec::new();
    let mut new_tool_use_ids: Vec<String> = Vec::new();
    let mut deferred_images: Vec<Value> = Vec::new();

    for part in parts {
        let ptype = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match ptype {
            "thinking" => {
                let sig = part.get("signature").and_then(|v| v.as_str()).unwrap_or("");
                // 对齐 CPA 531721bf 跨格式:commentary → 纯 text,不进 reasoning_content
                if is_codex_commentary_signature_marker(sig) {
                    if let Some(t) = part.get("thinking").and_then(|v| v.as_str())
                        && !t.is_empty()
                    {
                        content_items.push(json!({"type": "text", "text": t}));
                    }
                } else if role == "assistant"
                    && should_map_thinking_to_reasoning(part)
                    && let Some(t) = part.get("thinking").and_then(|v| v.as_str())
                    && !t.trim().is_empty()
                {
                    reasoning_parts.push(t.to_string());
                }
            }
            "redacted_thinking" => { /* 显式忽略 */ }
            "text" => {
                if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                    // 对齐 system 路径:只剥前导归属行,同块后续正文保留
                    let t = super::strip_attribution_line(t);
                    if !t.trim().is_empty() {
                        content_items.push(json!({"type": "text", "text": t}));
                    }
                }
            }
            "image" => {
                if let Some(url) = image_to_url(part) {
                    content_items.push(json!({
                        "type": "image_url",
                        "image_url": {"url": url}
                    }));
                }
            }
            "document" | "container_upload" => {
                if let Some(file) = document_to_openai_file(part) {
                    content_items.push(file);
                }
            }
            "tool_use" => {
                if role == "assistant" {
                    let id = part.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let name = part.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    if !id.is_empty() {
                        new_tool_use_ids.push(id.to_string());
                        if !name.is_empty() {
                            tool_name_by_id.insert(id.to_string(), name.to_string());
                        }
                    }
                    let args = part
                        .get("input")
                        .map(|i| i.to_string())
                        .unwrap_or_else(|| "{}".to_string());
                    tool_calls.push(json!({
                        "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": args}
                    }));
                }
            }
            "tool_result" => {
                let tool_call_id = part
                    .get("tool_use_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let content_val = part.get("content").cloned().unwrap_or(json!(""));
                let (out_content, images) = convert_tool_result_content(&content_val);
                deferred_images.extend(images);
                let mut tool_msg = json!({
                    "role": "tool",
                    "tool_call_id": tool_call_id,
                    "content": out_content
                });
                // 对齐 CPA:已知 tool_use 名时回填 name
                if let Some(name) = tool_name_by_id.get(tool_call_id) {
                    tool_msg["name"] = json!(name);
                }
                tool_results.push(tool_msg);
            }
            _ => {}
        }
    }

    let mut main_msg = None;
    if role == "assistant" {
        let has_content = !content_items.is_empty();
        let has_reasoning = !reasoning_parts.is_empty();
        let has_tool_calls = !tool_calls.is_empty();
        if has_content || has_reasoning || has_tool_calls {
            let mut msg = json!({"role": "assistant"});
            if has_tool_calls && !has_content {
                // 省略 content 键
            } else if has_content {
                msg["content"] = Value::Array(content_items);
            } else {
                msg["content"] = json!("");
            }

            if has_reasoning {
                msg["reasoning_content"] = json!(reasoning_parts.join("\n\n"));
            }
            if has_tool_calls {
                msg["tool_calls"] = Value::Array(tool_calls);
            }
            main_msg = Some(msg);
        }
    } else {
        let mut items = content_items;
        items.extend(deferred_images);
        if !items.is_empty() {
            main_msg = Some(json!({"role": role, "content": items}));
        }
    }

    Ok((tool_results, main_msg, new_tool_use_ids))
}

/// tool_result content → (tool 消息 content, 图片 parts)。
/// 对齐 sub2api convertToolResultOutput:文本(text 数组 "\n\n" join)始终留在
/// tool 消息,有图也不例外(sub2api 同样不清文本);内嵌 image 抽出到随后的
/// user 消息 parts。空内容 → "(no output)" 占位(对齐 DSH flattenText(...) ||
/// '(no output)' / sub2api "(empty)")。
fn convert_tool_result_content(content: &Value) -> (Value, Vec<Value>) {
    match content {
        Value::String(s) => {
            if s.trim().is_empty() {
                (Value::String("(no output)".to_string()), Vec::new())
            } else {
                (content.clone(), Vec::new())
            }
        }
        Value::Array(parts) => {
            let mut texts: Vec<&str> = Vec::new();
            let mut images: Vec<Value> = Vec::new();
            for p in parts {
                match p.get("type").and_then(|t| t.as_str()) {
                    // 对齐 sub2api b.Text != "":仅精确空串滤除
                    Some("text") => {
                        if let Some(t) = p.get("text").and_then(|v| v.as_str())
                            && !t.is_empty()
                        {
                            texts.push(t);
                        }
                    }
                    Some("image") => {
                        if let Some(url) = image_to_url(p) {
                            images.push(json!({"type": "image_url", "image_url": {"url": url}}));
                        }
                    }
                    _ => {}
                }
            }
            let joined = texts.join("\n\n");
            if joined.is_empty() {
                (Value::String("(no output)".to_string()), images)
            } else {
                (Value::String(joined), images)
            }
        }
        Value::Object(_) => {
            if content.get("type").and_then(|t| t.as_str()) == Some("image")
                && let Some(url) = image_to_url(content)
            {
                return (
                    Value::String("(no output)".to_string()),
                    vec![json!({"type": "image_url", "image_url": {"url": url}})],
                );
            }
            match content.get("text").and_then(|v| v.as_str()) {
                Some(t) if !t.trim().is_empty() => (Value::String(t.to_string()), Vec::new()),
                _ => (Value::String("(no output)".to_string()), Vec::new()),
            }
        }
        _ => (Value::String("(no output)".to_string()), Vec::new()),
    }
}

/// image block → data URL(base64)或 url
/// 对齐 convertClaudeContentPart:media_type 空默认 application/octet-stream,
/// 无 source 时回退到顶层 url。
fn image_to_url(part: &Value) -> Option<String> {
    let url = part.get("source").and_then(|source| {
        let media_type = source
            .get("media_type")
            .and_then(|v| v.as_str())
            .unwrap_or("application/octet-stream");
        match source.get("type").and_then(|v| v.as_str()) {
            Some("base64") => {
                let data = source.get("data").and_then(|v| v.as_str())?;
                Some(format!("data:{media_type};base64,{data}"))
            }
            Some("url") => source
                .get("url")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            _ => None,
        }
    });
    url.or_else(|| {
        part.get("url")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    })
}

/// document/container_upload → OpenAI chat file part
/// (对齐 CPA convertClaudeFilePartToOpenAI:base64 only,任意 mime)
fn document_to_openai_file(part: &Value) -> Option<Value> {
    use base64::Engine;
    let source = part.get("source")?;
    if source.get("type").and_then(|v| v.as_str()) != Some("base64") {
        return None;
    }
    let data = source
        .get("data")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()?;
    if decoded.is_empty() {
        return None;
    }
    let mime_type = source
        .get("media_type")
        .or_else(|| source.get("mime_type"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream");
    let filename = part.get("filename").and_then(|v| v.as_str()).unwrap_or("");
    let reencoded = base64::engine::general_purpose::STANDARD.encode(&decoded);
    Some(json!({
        "type": "file",
        "file": {
            "filename": filename,
            "file_data": format!("data:{mime_type};base64,{reencoded}")
        }
    }))
}

/// tool_choice 映射:auto→auto, any→required, tool→specific function
/// 命名 choice(tool)只有在指向已声明工具时保留,否则丢弃
/// (对齐 sub2api convertAnthropicToolChoiceToChat 的 tool 分支)。
/// 单个 Claude 工具 → Chat function 工具;Anthropic 服务端工具返回 None
/// (无法在客户端执行,对齐 sub2api 826ff2a70 anthropicToolsToChatTools)。
fn convert_chat_tool(tool: &mut Value) -> Option<Value> {
    let name = tool.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let tool_type = tool.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if super::is_anthropic_server_tool_type(tool_type) {
        return None;
    }
    let description = tool
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let mut fn_obj = json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": {"type": "object", "properties": {}, "required": []}
        }
    });
    let required_is_null = tool
        .pointer("/input_schema/required")
        .is_some_and(Value::is_null);
    if let Some(schema) = tool.get_mut("input_schema").map(std::mem::take) {
        fn_obj["function"]["parameters"] = super::normalize_object_schema_properties(schema);
    }
    // required 缺省时补空数组；显式 null 已在 schema 归一化中删除，须保持缺省。
    let params = &mut fn_obj["function"]["parameters"];
    if params.get("type").and_then(|v| v.as_str()) == Some("object")
        && params.get("properties").is_some()
        && params.get("required").is_none()
        && !required_is_null
    {
        params["required"] = json!([]);
    }
    Some(fn_obj)
}

fn convert_tool_choice(tc: &Value, declared: &HashSet<String>) -> Option<Value> {
    let ty = tc.get("type").and_then(|v| v.as_str())?;
    match ty {
        "auto" => Some(json!("auto")),
        "any" => Some(json!("required")),
        "none" => Some(json!("none")),
        "tool" => {
            let name = tc.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if !declared.contains(name) {
                return None;
            }
            Some(json!({"type": "function", "function": {"name": name}}))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basic_conversion() {
        let mut body = json!({
            "model": "test-opus-5",
            "messages": [{"role": "user", "content": "hello"}],
            "max_tokens": 1024
        });
        convert_to_openai_chat(&mut body, "gpt-4").unwrap();
        assert_eq!(body["model"], "gpt-4");
        assert_eq!(body["messages"][0]["role"], "user");
    }

    #[test]
    fn test_tool_schema_normalizes_boolean_subschemas() {
        let mut body = json!({
            "messages": [{"role": "user", "content": "hello"}],
            "tools": [{"name": "patch_tool", "input_schema": {
                "type": "object",
                "properties": {
                    "patch": {"type": "array", "items": true},
                    "anything": true,
                    "disabled": false,
                    "flag": {"type": "boolean", "default": true, "enum": [true, false]},
                    "either": {"anyOf": [true, {"type": "string"}]},
                    "nested": {"type": "object", "additionalProperties": true}
                },
                "additionalProperties": false,
                "$defs": {"wildcard": true}
            }}]
        });
        convert_to_openai_chat(&mut body, "gpt-4").unwrap();
        let schema = &body["tools"][0]["function"]["parameters"];
        assert_eq!(schema["properties"]["patch"]["items"], json!({}));
        assert_eq!(schema["properties"]["anything"], json!({}));
        assert_eq!(schema["properties"]["either"]["anyOf"][0], json!({}));
        assert_eq!(schema["$defs"]["wildcard"], json!({}));
        assert_eq!(schema["properties"]["disabled"], false);
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["properties"]["nested"]["additionalProperties"], true);
        assert_eq!(schema["properties"]["flag"]["default"], true);
        assert_eq!(schema["properties"]["flag"]["enum"], json!([true, false]));
    }

    #[test]
    fn test_tool_schema_drops_null_required() {
        let mut body = json!({
            "messages": [],
            "tools": [{
                "name": "edit",
                "input_schema": {
                    "type": "object",
                    "required": null,
                    "properties": {
                        "nested": {"type": "object", "required": null, "properties": {}},
                        "sample": {"type": "object", "default": {"required": null}}
                    }
                }
            }]
        });
        convert_to_openai_chat(&mut body, "gpt-4").unwrap();
        let schema = &body["tools"][0]["function"]["parameters"];
        assert!(schema.get("required").is_none());
        assert!(schema["properties"]["nested"].get("required").is_none());
        assert_eq!(
            schema["properties"]["sample"]["default"]["required"],
            json!(null)
        );
    }

    #[test]
    fn test_system_string() {
        let mut body = json!({
            "model": "test",
            "system": "You are helpful",
            "messages": [{"role": "user", "content": "hi"}]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        assert_eq!(body["messages"][0]["role"], "system");
        // content 为 text 数组(对齐 system 数组形态)
        assert_eq!(body["messages"][0]["content"][0]["text"], "You are helpful");
    }

    #[test]
    fn test_chat_strips_claude_triggers() {
        let mut body = json!({
            "model": "test",
            "system": r#"
You are an interactive agent that helps users according to your "Output Style", which describes how you should respond to user queries.

# Memory
Memory path: /home/.claude/memory

# Language
Always respond in zh-CN.

# Output Style: Concise
Be very concise.
## Sub-rule
Never ramble.

# Harness
This iteration of Claude is Claude Fable 5, a model in Anthropic's Claude 5 family.
- Tools run behind a user-selected permission mode.

IMPORTANT: Assist with authorized security testing.
"#,
            "messages": [{"role": "user", "content": "hi"}]
        });
        convert_to_openai_chat(&mut body, "gpt-4o").unwrap();
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], "system");
        let content = msgs[0]["content"][0]["text"].as_str().unwrap();

        // 保留的块
        assert!(content.contains("# Memory"));
        assert!(content.contains("Memory path: /home/.claude/memory"));
        assert!(content.contains("# Language"));
        assert!(content.contains("zh-CN"));
        assert!(content.contains("# Harness"));
        assert!(content.contains("Tools run behind a user-selected permission mode."));

        // 剥离的块
        assert!(!content.contains("Output Style"));
        assert!(!content.contains("Be very concise"));
        assert!(!content.contains("## Sub-rule"));
        assert!(!content.contains("This iteration of Claude is"));
        assert!(!content.contains("IMPORTANT: Assist with authorized security testing"));
    }

    #[test]
    fn test_chat_strips_claude_triggers_array_system() {
        let mut body = json!({
            "model": "test",
            "system": [
                {"type": "text", "text": "# Output Style: Concise\nBe brief.\n# Memory\nPath: /m"},
                {"type": "text", "text": "# Concise Style Active\nShort.\n# Language\nzh-CN"}
            ],
            "messages": [{"role": "user", "content": "hi"}]
        });
        convert_to_openai_chat(&mut body, "gpt-4o").unwrap();
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], "system");
        let content_blocks = msgs[0]["content"].as_array().unwrap();
        assert_eq!(content_blocks.len(), 2);

        let t0 = content_blocks[0]["text"].as_str().unwrap();
        assert!(t0.contains("# Memory"));
        assert!(!t0.contains("# Output Style:"));

        let t1 = content_blocks[1]["text"].as_str().unwrap();
        assert!(t1.contains("# Language"));
        assert!(!t1.contains("# Concise Style Active"));
    }

    #[test]
    fn test_thinking_budget_to_effort() {
        let mut body = json!({
            "model": "test",
            "thinking": {"type": "enabled", "budget_tokens": 20000},
            "messages": []
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        assert_eq!(body["reasoning_effort"], "high");
    }

    #[test]
    fn test_tool_use_and_result() {
        let mut body = json!({
            "model": "test",
            "messages": [
                {"role": "user", "content": "weather please"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "get_weather", "input": {"city": "beijing"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "sunny"}
                ]}
            ]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let msgs = body["messages"].as_array().unwrap();
        // [user, assistant(tool_calls), tool] —— tool_result 紧跟 assistant tool_calls
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["tool_calls"][0]["function"]["name"], "get_weather");
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[2]["tool_call_id"], "t1");
        // 对齐 CPA toolNameByID:回填 name
        assert_eq!(msgs[2]["name"], "get_weather");
    }

    #[test]
    fn test_tool_result_name_from_prior_tool_use() {
        // 跨消息累计:name 来自前面的 tool_use id 映射
        let mut body = json!({
            "model": "test",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "c1", "name": "Read", "input": {"p": "a"}},
                    {"type": "tool_use", "id": "c2", "name": "Write", "input": {"p": "b"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "c2", "content": "ok"},
                    {"type": "tool_result", "tool_use_id": "c1", "content": "data"},
                    {"type": "tool_result", "tool_use_id": "orphan", "content": "nope"}
                ]}
            ]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let msgs = body["messages"].as_array().unwrap();
        // assistant + three tool messages
        let tools: Vec<_> = msgs.iter().filter(|m| m["role"] == "tool").collect();
        assert_eq!(tools.len(), 3);
        assert_eq!(tools[0]["tool_call_id"], "c2");
        assert_eq!(tools[0]["name"], "Write");
        assert_eq!(tools[1]["tool_call_id"], "c1");
        assert_eq!(tools[1]["name"], "Read");
        assert_eq!(tools[2]["tool_call_id"], "orphan");
        assert!(tools[2].get("name").is_none());
    }

    #[test]
    fn test_consecutive_assistant_turns_not_merged() {
        // Claude→OpenAI 不 merge(对齐 CPA,只有反向需要 merge)
        let mut body = json!({
            "model": "test",
            "messages": [
                {"role": "assistant", "content": [{"type": "thinking", "thinking": "t1"}]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "answer"},
                    {"type": "tool_use", "id": "c1", "name": "Read", "input": {"p": "a"}}
                ]},
                {"role": "user", "content": "go"}
            ]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "assistant");
        assert_eq!(msgs[0]["reasoning_content"], "t1");
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["content"][0]["text"], "answer");
        assert_eq!(msgs[1]["tool_calls"][0]["id"], "c1");
        assert_eq!(msgs[2]["role"], "user");
    }

    #[test]
    fn test_image_base64() {
        let mut body = json!({
            "model": "test",
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
            ]}]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let c = &body["messages"][0]["content"][0];
        assert_eq!(c["type"], "image_url");
        assert_eq!(c["image_url"]["url"], "data:image/png;base64,AAAA");
    }

    #[test]
    fn test_tools_schema() {
        let mut body = json!({
            "model": "test",
            "messages": [],
            "tools": [{
                "name": "t",
                "description": "tool",
                "input_schema": {"type": "object", "properties": {"a": {"type": "string"}}}
            }]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(
            body["tools"][0]["function"]["parameters"]["properties"]["a"]["type"],
            "string"
        );
    }

    #[test]
    fn test_system_array_with_empty_blocks() {
        let mut body = json!({
            "model": "test",
            "system": [
                {"type": "text", "text": "You are helpful"},
                {"type": "text", "text": ""},
                {"type": "text", "text": "Answer concisely"}
            ],
            "messages": []
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        // 空块剥离,text 数组保留非空项(对齐 appendSystemContent)
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["text"], "You are helpful");
        assert_eq!(content[1]["text"], "Answer concisely");
    }

    #[test]
    fn test_redacted_thinking_ignored() {
        let mut body = json!({
            "model": "test",
            "messages": [{
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "answer"},
                    {"type": "redacted_thinking"}
                ]
            }]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        // redacted_thinking 应被显式忽略
        let msg = &body["messages"][0];
        assert_eq!(msg["content"][0]["text"], "answer");
        assert_eq!(msg["content"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_empty_tools_array() {
        // 无存活工具时不写 tools 字段(对齐 sub2api `len(out.Tools) > 0`)
        let mut body = json!({
            "model": "test",
            "messages": [],
            "tools": []
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        assert_eq!(body["messages"], json!([]));
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn test_anthropic_server_tools_excluded_from_chat_functions() {
        // 对齐 sub2api 826ff2a70:排除全部 Anthropic 服务端工具,
        // 但保留 computer use 等同样无 input_schema 的客户端工具
        let mut body = json!({
            "model": "test",
            "messages": [],
            "tools": [
                {"type": "web_search_20250305", "name": "web_search"},
                {"type": "web_search_20260999", "name": "web_search_future"},
                {"type": "code_execution_20250522", "name": "code_exec_1"},
                {"type": "code_execution_20250825", "name": "code_exec_2"},
                {"type": "code_execution_20260120", "name": "code_exec_3"},
                {"type": "code_execution_20260521", "name": "code_exec_4"},
                {"type": "web_fetch_20250910", "name": "web_fetch_1"},
                {"type": "web_fetch_20260209", "name": "web_fetch_2"},
                {"type": "web_fetch_20260309", "name": "web_fetch_3"},
                {"type": "web_fetch_20260318", "name": "web_fetch_4"},
                {"type": "advisor_20260301", "name": "advisor"},
                {"type": "tool_search_tool_regex_20251119", "name": "tool_search_regex"},
                {"type": "tool_search_tool_bm25_20251119", "name": "tool_search_bm25"},
                {"type": "computer_20250124", "name": "computer"},
                {"name": "regular", "input_schema": {"type": "object"}}
            ],
            "tool_choice": {"type": "tool", "name": "advisor"}
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let tools = body["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert_eq!(names, vec!["computer", "regular"]);
        // 被丢弃的服务端工具不能残留在 tool_choice 里
        assert!(body.get("tool_choice").is_none());
    }

    #[test]
    fn test_web_search_tools_filtered_dropped() {
        // web 服务端工具丢弃(无 Chat Completions 等价,对齐 anthropicToolsToChatTools);
        // 全被过滤时整个 tools 字段不写
        let mut body = json!({
            "model": "test",
            "messages": [],
            "tools": [
                {"type": "web_search_20250305", "name": "web_search", "input_schema": {"type": "object"}},
                {"name": "regular", "input_schema": {"type": "object"}}
            ],
            "tool_choice": {"type": "tool", "name": "regular"}
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "regular");
        assert_eq!(body["tool_choice"]["function"]["name"], "regular");

        // 只剩 web_search → tools 不写,choice 丢弃
        let mut body2 = json!({
            "model": "test",
            "messages": [],
            "tools": [{"type": "web_search_20260209", "name": "web_search", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "tool", "name": "web_search"}
        });
        convert_to_openai_chat(&mut body2, "gpt").unwrap();
        assert!(body2.get("tools").is_none());
        assert!(body2.get("tool_choice").is_none());
    }

    #[test]
    fn test_system_attribution_line_keeps_rest() {
        // 对齐 sub2api be4a4990:归属行与指令同块只删行,不丢整块
        let mut body = json!({
            "model": "test",
            "system": "x-anthropic-billing-header: fp=abc\nKeep these instructions.",
            "messages": []
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["text"], "Keep these instructions.");
    }

    #[test]
    fn test_system_reminder_attribution_line_keeps_rest() {
        // role=system 混合归属行:只剥行,剩余指令进 reminder
        let mut body = json!({
            "model": "test",
            "messages": [
                {"role": "system", "content": "x-anthropic-billing-header: fp=abc\npermissions note"},
                {"role": "user", "content": "hi"}
            ]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        let sys = msgs[0]["content"][0]["text"].as_str().unwrap();
        assert!(sys.contains("<system-reminder>"));
        assert!(sys.contains("permissions note"));
        assert!(!sys.contains("x-anthropic-billing-header"));
    }

    #[test]
    fn test_claude_target_keeps_claude_identity() {
        let mut body = json!({
            "model": "test",
            "system": [
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."}
            ],
            "messages": []
        });

        convert_to_openai_chat(&mut body, "claude-opus-5").unwrap();

        assert_eq!(
            body["messages"][0]["content"][0]["text"],
            "You are Claude Code, Anthropic's official CLI for Claude."
        );
    }

    #[test]
    fn test_system_omitted_when_all_filtered() {
        for system in [
            "  x-anthropic-billing-header: fp=abc123",
            "You are Claude Code, Anthropic's official CLI for Claude.",
        ] {
            let mut body = json!({
                "model": "test",
                "system": system,
                "messages": [{"role": "user", "content": "hi"}]
            });
            convert_to_openai_chat(&mut body, "gpt").unwrap();
            assert_eq!(body["messages"].as_array().unwrap().len(), 1, "{system}");
            assert_eq!(body["messages"][0]["role"], "user", "{system}");
        }
    }

    #[test]
    fn test_system_filters_attribution_and_claude_identity() {
        let mut body = json!({
            "model": "test",
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: fp=xyz"},
                {"type": "text", "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."},
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
                {"type": "text", "text": "You are helpful"}
            ],
            "messages": [{"role": "user", "content": "hi"}]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["text"], "You are helpful");
    }

    #[test]
    fn test_message_text_attribution_stripped() {
        let mut body = json!({
            "model": "test",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "x-anthropic-billing-header: fp=xyz"},
                {"type": "text", "text": "real question"}
            ]}]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["text"], "real question");
    }

    #[test]
    fn test_message_text_attribution_line_keeps_rest() {
        // 同块归属行 + 正文:只剥行,不丢整块
        let mut body = json!({
            "model": "test",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "x-anthropic-billing-header: fp=xyz\nreal question"}
            ]}]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["text"], "real question");
    }

    #[test]
    fn test_document_block_to_openai_file() {
        let mut body = json!({
            "model": "test",
            "messages": [{"role": "user", "content": [
                {"type": "document", "filename": "doc.pdf",
                 "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0xLjQK"}}
            ]}]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let part = &body["messages"][0]["content"][0];
        assert_eq!(part["type"], "file");
        assert_eq!(part["file"]["filename"], "doc.pdf");
        assert_eq!(
            part["file"]["file_data"],
            "data:application/pdf;base64,JVBERi0xLjQK"
        );
    }

    #[test]
    fn test_document_without_filename_defaults_empty() {
        let mut body = json!({
            "model": "test",
            "messages": [{"role": "user", "content": [
                {"type": "document",
                 "source": {"type": "base64", "media_type": "text/plain", "data": "aGVsbG8="}}
            ]}]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let part = &body["messages"][0]["content"][0];
        assert_eq!(part["type"], "file");
        assert_eq!(part["file"]["filename"], "");
        assert_eq!(part["file"]["file_data"], "data:text/plain;base64,aGVsbG8=");
    }

    #[test]
    fn test_document_invalid_or_non_base64_dropped() {
        let mut body = json!({
            "model": "test",
            "messages": [{"role": "user", "content": [
                {"type": "document", "source": {"type": "url", "url": "https://example.com/a.pdf"}},
                {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "!!!"}},
                {"type": "text", "text": "keep"}
            ]}]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["text"], "keep");
    }

    #[test]
    fn test_container_upload_maps_like_document() {
        let mut body = json!({
            "model": "test",
            "messages": [{"role": "user", "content": [
                {"type": "container_upload", "filename": "blob.bin",
                 "source": {"type": "base64", "data": "AQID"}}
            ]}]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let part = &body["messages"][0]["content"][0];
        assert_eq!(part["type"], "file");
        assert_eq!(part["file"]["filename"], "blob.bin");
        assert_eq!(
            part["file"]["file_data"],
            "data:application/octet-stream;base64,AQID"
        );
    }

    #[test]
    fn test_thinking_signature_gate_maps_unsigned_and_gpt() {
        // 无签回放; Claude/未知签名整块扔; GPT gAAAA 回放正文,签名不进 body
        let mut body = json!({
            "model": "test",
            "messages": [{"role": "assistant", "content": [
                {"type": "thinking", "thinking": "unsigned"},
                {"type": "thinking", "thinking": "claude-signed", "signature": "C4x2-opaque"},
                {"type": "thinking", "thinking": "gpt-signed", "signature": "gAAAA-fake"},
                {"type": "text", "text": "answer"}
            ]}]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let msg = &body["messages"][0];
        assert_eq!(msg["reasoning_content"], "unsigned\n\ngpt-signed");
        assert_eq!(msg["content"][0]["text"], "answer");
        let reasoning = msg["reasoning_content"].as_str().unwrap();
        assert!(!reasoning.contains("gAAAA"));
        assert!(!reasoning.contains("C4x2"));
    }

    #[test]
    fn test_thinking_grok_model_does_not_pass_foreign_signature() {
        // chat 无 grok 特例: Claude 签名整块扔,不抄 responses 任意放行
        let mut body = json!({
            "model": "test",
            "messages": [{"role": "assistant", "content": [
                {"type": "thinking", "thinking": "keep-out", "signature": "C4x2 opaque"},
                {"type": "text", "text": "answer"}
            ]}]
        });
        convert_to_openai_chat(&mut body, "grok-3").unwrap();
        let msg = &body["messages"][0];
        assert!(msg.get("reasoning_content").is_none());
        assert_eq!(msg["content"][0]["text"], "answer");
    }

    #[test]
    fn test_tool_result_array_joined_to_string() {
        let mut body = json!({
            "model": "test",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "f", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": [
                        {"type": "text", "text": "part1"},
                        {"type": "text", "text": "part2"}
                    ]}
                ]}
            ]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let tool_msg = &body["messages"][1];
        assert_eq!(tool_msg["role"], "tool");
        assert_eq!(tool_msg["content"], "part1\n\npart2");
    }

    #[test]
    fn test_tool_result_image_extracted_to_user_message() {
        // 图片抽出(对齐 sub2api):图片并入随后 user 消息 parts 尾部,
        // 文本留 tool 消息
        let mut body = json!({
            "model": "test",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "f", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": [
                        {"type": "text", "text": "see:"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA"}}
                    ]}
                ]}
            ]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        // 对齐 sub2api:文本始终留 tool 消息,仅图片抽出
        let tool_msg = &body["messages"][1];
        assert_eq!(tool_msg["role"], "tool");
        assert_eq!(tool_msg["content"], "see:");
        let user_msg = &body["messages"][2];
        assert_eq!(user_msg["role"], "user");
        assert_eq!(user_msg["content"][0]["type"], "image_url");
    }

    #[test]
    fn test_tool_result_image_only_placeholder() {
        // 只有图片:tool 消息占位,图片进随后 user 消息
        let mut body = json!({
            "model": "test",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "f", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": [
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA"}}
                    ]}
                ]}
            ]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        assert_eq!(body["messages"][1]["content"], "(no output)");
        assert_eq!(body["messages"][2]["content"][0]["type"], "image_url");
    }

    fn make_tool_result_body(content: serde_json::Value) -> serde_json::Value {
        json!({
            "model": "test",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "f", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": content}
                ]}
            ]
        })
    }

    #[test]
    fn test_tool_result_empty_and_whitespace_content() {
        for (content, expected) in [
            (json!(""), "(no output)"),
            (json!([]), "(no output)"),
            (json!([{"type": "text", "text": "  \n  "}]), "  \n  "),
        ] {
            let mut body = make_tool_result_body(content.clone());
            convert_to_openai_chat(&mut body, "gpt").unwrap();
            assert_eq!(body["messages"][1]["content"], expected, "{content}");
        }
    }

    #[test]
    fn test_schema_properties_filled() {
        let mut body = json!({
            "model": "test",
            "messages": [],
            "tools": [{
                "name": "t",
                "description": "tool",
                "input_schema": {"type": "object"}
            }]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        assert_eq!(
            body["tools"][0]["function"]["parameters"]["properties"],
            json!({})
        );
    }

    #[test]
    fn test_stop_single_is_string() {
        let mut body = json!({
            "model": "test",
            "messages": [],
            "stop_sequences": ["END"]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        assert_eq!(body["stop"], "END");
    }

    #[test]
    fn test_temperature_suppresses_top_p() {
        let mut body = json!({
            "model": "test",
            "messages": [],
            "temperature": 0.5,
            "top_p": 0.9
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        assert_eq!(body["temperature"], 0.5);
        assert!(body.get("top_p").is_none());
    }

    #[test]
    fn test_o1_mini_uses_model_compatible_fields() {
        let mut body = json!({
            "model": "test",
            "system": "You are helpful",
            "messages": [],
            "max_tokens": 1024,
            "temperature": 0.2,
            "top_p": 0.8
        });
        convert_to_openai_chat(&mut body, "o1-mini").unwrap();
        assert_eq!(body["max_completion_tokens"], 1024);
        assert!(body.get("max_tokens").is_none());
        assert!(body.get("temperature").is_none());
        assert_eq!(body["top_p"], 0.8);
        assert_eq!(body["messages"][0]["role"], "system");
    }

    #[test]
    fn test_o3_mini_uses_developer_role() {
        let mut body = json!({
            "model": "test",
            "system": "You are helpful",
            "messages": [],
            "max_tokens": 1024,
            "temperature": 0.2,
            "top_p": 0.8
        });
        convert_to_openai_chat(&mut body, "o3-mini").unwrap();
        assert_eq!(body["max_completion_tokens"], 1024);
        assert!(body.get("temperature").is_none());
        assert_eq!(body["top_p"], 0.8);
        assert_eq!(body["messages"][0]["role"], "developer");
    }

    #[test]
    fn test_gpt_standard_model_field_adaptation() {
        // 合并 4 个标准 GPT-5/6 分支测试
        struct Case {
            name: &'static str,
            model: &'static str,
            has_reasoning: bool,
            expect_max_completion_tokens: bool,
            expect_temperature_dropped: bool,
            expect_top_p_dropped: bool,
            expect_developer_role: bool,
        }

        let cases = vec![
            Case {
                name: "gpt-5.2 named variant with reasoning",
                model: "gpt-5.2-chat-latest",
                has_reasoning: false,
                expect_max_completion_tokens: true,
                expect_temperature_dropped: true,
                expect_top_p_dropped: true,
                expect_developer_role: true,
            },
            Case {
                name: "gpt-5.2 without reasoning",
                model: "gpt-5.2",
                has_reasoning: false,
                expect_max_completion_tokens: true,
                expect_temperature_dropped: false,
                expect_top_p_dropped: true,
                expect_developer_role: true,
            },
            Case {
                name: "gpt-5.2 dated snapshot",
                model: "gpt-5.2-2025-12-11",
                has_reasoning: false,
                expect_max_completion_tokens: true,
                expect_temperature_dropped: false,
                expect_top_p_dropped: false,
                expect_developer_role: true,
            },
            Case {
                name: "gpt-5.2 with reasoning effort",
                model: "gpt-5.2",
                has_reasoning: true,
                expect_max_completion_tokens: true,
                expect_temperature_dropped: true,
                expect_top_p_dropped: true,
                expect_developer_role: true,
            },
        ];

        for case in cases {
            let mut body = json!({
                "model": "test",
                "system": "You are helpful",
                "messages": [],
                "max_tokens": 1024,
                "temperature": 0.2,
                "top_p": 0.8
            });
            if case.has_reasoning {
                body["output_config"] = json!({"effort": "high"});
            }

            convert_to_openai_chat(&mut body, case.model).unwrap();

            if case.expect_max_completion_tokens {
                assert_eq!(
                    body["max_completion_tokens"], 1024,
                    "Failed at case: {}",
                    case.name
                );
                assert!(
                    body.get("max_tokens").is_none(),
                    "Failed at case: {}",
                    case.name
                );
            }

            if case.expect_temperature_dropped {
                assert!(
                    body.get("temperature").is_none(),
                    "Failed at case: {}",
                    case.name
                );
            } else {
                assert_eq!(body["temperature"], 0.2, "Failed at case: {}", case.name);
            }

            if case.expect_top_p_dropped {
                assert!(body.get("top_p").is_none(), "Failed at case: {}", case.name);
            }

            if case.expect_developer_role {
                assert_eq!(
                    body["messages"][0]["role"], "developer",
                    "Failed at case: {}",
                    case.name
                );
            }
        }

        // GPT-6 Astra 测试（支持多个模型名）
        for model in ["gpt-6-astra", "gpt-6-astra-2026-09-03"] {
            let mut body = json!({
                "model": "test",
                "system": "You are helpful",
                "messages": [],
                "max_tokens": 1024,
                "temperature": 0.2,
                "top_p": 0.8
            });
            convert_to_openai_chat(&mut body, model).unwrap();
            assert_eq!(body["max_completion_tokens"], 1024, "{model}");
            assert!(body.get("max_tokens").is_none(), "{model}");
            assert!(body.get("temperature").is_none(), "{model}");
            assert!(body.get("top_p").is_none(), "{model}");
            assert_eq!(body["messages"][0]["role"], "developer", "{model}");
        }
    }

    #[test]
    fn test_unrecognized_gpt_models_keep_default_fields() {
        for model in ["gpt-7", "gpt-6-astra-2026-99-03", "gpt-6-astra-pro"] {
            let mut body = json!({
                "model": "test",
                "system": "You are helpful",
                "messages": [],
                "max_tokens": 1024,
                "temperature": 0.2,
                "top_p": 0.8
            });
            convert_to_openai_chat(&mut body, model).unwrap();
            assert_eq!(body["max_tokens"], 1024, "{model}");
            assert_eq!(body["temperature"], 0.2, "{model}");
            assert!(body.get("top_p").is_none(), "{model}");
            assert_eq!(body["messages"][0]["role"], "system", "{model}");
        }
    }

    #[test]
    fn test_gpt52_disabled_thinking_keeps_sampling() {
        let mut body = json!({
            "model": "test",
            "system": "You are helpful",
            "thinking": {"type": "disabled"},
            "messages": [],
            "max_tokens": 1024,
            "temperature": 0.2,
            "top_p": 0.8
        });
        convert_to_openai_chat(&mut body, "gpt-5.2").unwrap();
        assert_eq!(body["max_completion_tokens"], 1024);
        assert_eq!(body["temperature"], 0.2);
        assert_eq!(body["reasoning_effort"], "none");
        assert_eq!(body["messages"][0]["role"], "developer");
    }

    #[test]
    fn test_empty_message_content_dropped() {
        for content in [json!(""), Value::Null, json!([])] {
            let mut body = json!({
                "model": "test",
                "messages": [
                    {"role": "user", "content": content},
                    {"role": "assistant", "content": content}
                ]
            });
            convert_to_openai_chat(&mut body, "gpt").unwrap();
            assert_eq!(body["messages"], json!([]), "{content}");
        }
    }

    #[test]
    fn test_schema_required_array_filled() {
        // 严格上游(xAI)校验:properties 存在时 required 必须为数组。
        // 缺失补 []。已有 required 保持不动(不破坏约束)。
        let mut body = json!({
            "model": "test",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [
                {"name": "bash", "description": "run", "input_schema": {"type": "object", "properties": {"cmd": {"type": "string"}}}},
                {"name": "strict", "description": "s", "input_schema": {"type": "object", "properties": {"x": {"type": "string"}}, "required": ["x"]}},
                {"name": "bare", "description": "b"}
            ]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools[0]["function"]["parameters"]["required"], json!([]));
        assert_eq!(tools[1]["function"]["parameters"]["required"], json!(["x"]));
        assert_eq!(tools[2]["function"]["parameters"]["required"], json!([]));
    }

    #[test]
    fn test_tool_choice_mappings() {
        // 无存活工具 → 不写 tool_choice(对齐 sub2api 入口判断)
        let mut body = json!({
            "model": "test",
            "messages": [],
            "tool_choice": {"type": "auto"}
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        assert!(body.get("tool_choice").is_none());

        let mut body2 = json!({
            "model": "test",
            "messages": [],
            "tools": [{"name": "t", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "any"}
        });
        convert_to_openai_chat(&mut body2, "gpt").unwrap();
        assert_eq!(body2["tool_choice"], "required");

        // 命名 choice 指向已声明工具 → 保留
        let mut body3 = json!({
            "model": "test",
            "messages": [],
            "tools": [{"name": "search", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "tool", "name": "search"}
        });
        convert_to_openai_chat(&mut body3, "gpt").unwrap();
        assert_eq!(body3["tool_choice"]["type"], "function");
        assert_eq!(body3["tool_choice"]["function"]["name"], "search");

        // 命名 choice 指向未声明工具 → 丢弃(对齐 sub2api tool 分支)
        let mut body4 = json!({
            "model": "test",
            "messages": [],
            "tools": [{"name": "search", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "tool", "name": "ghost"}
        });
        convert_to_openai_chat(&mut body4, "gpt").unwrap();
        assert!(body4.get("tool_choice").is_none());
    }

    #[test]
    fn test_parallel_tool_calls_disabled() {
        // 对齐 CPA 49eec664:disable_parallel_tool_use → parallel_tool_calls: false
        let mut body = json!({
            "model": "test",
            "messages": [],
            "tool_choice": {"type": "auto", "disable_parallel_tool_use": true},
            "tools": [{"name": "f", "input_schema": {"type": "object"}}]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        assert_eq!(body["parallel_tool_calls"], false);

        // 未显式关闭 → 不写(OpenAI 默认开)
        let mut body2 = json!({
            "model": "test",
            "messages": [],
            "tool_choice": {"type": "auto"},
            "tools": [{"name": "f", "input_schema": {"type": "object"}}]
        });
        convert_to_openai_chat(&mut body2, "gpt").unwrap();
        assert!(body2.get("parallel_tool_calls").is_none());
    }

    #[test]
    fn test_message_system_reminder_to_user() {
        // messages 内 role=system:提取文本包 <system-reminder> 转 user(对齐 CPA)
        let mut body = json!({
            "model": "test",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "system", "content": [
                    {"type": "text", "text": "Token usage: 1/2; 1 remaining"}
                ]}
            ]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["content"], json!([{"type": "text", "text": "hi"}]));
        assert_eq!(msgs[1]["role"], "user");
        // system reminder 也走 convert_message 归一化为数组
        assert_eq!(msgs[1]["content"][0]["type"], "text");
        assert!(
            msgs[1]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("<system-reminder>")
        );
        assert!(
            msgs[1]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Token usage")
        );
    }

    #[test]
    fn test_message_system_attribution_reminder_dropped() {
        // role=system 内容全为 attribution → 不输出 user 消息(一致)
        let mut body = json!({
            "model": "test",
            "messages": [
                {"role": "system", "content": "  x-anthropic-billing-header: fp=abc"}
            ]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 0);
    }

    #[test]
    fn test_user_param_passthrough() {
        // user 参数透传(一致)
        let mut body = json!({
            "model": "test",
            "messages": [],
            "user": "user-abc"
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        assert_eq!(body["user"], "user-abc");
    }

    #[test]
    fn test_top_level_key_order() {
        // 对齐 顶层键序:model,max_tokens,temperature/top_p,stop,stream,
        // reasoning_effort,messages,tools,tool_choice,user
        let mut body = json!({
            "model": "test",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 100,
            "temperature": 0.5,
            "stop_sequences": ["END"],
            "stream": true,
            "thinking": {"type": "enabled", "budget_tokens": 4096},
            "tools": [{"name": "t", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "auto"},
            "user": "u1"
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let keys: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        let expected = [
            "model",
            "max_tokens",
            "temperature",
            "stop",
            "stream",
            "reasoning_effort",
            "messages",
            "tools",
            "tool_choice",
            "user",
            "stream_options",
        ];
        assert_eq!(keys, expected);
        assert_eq!(body["stream_options"]["include_usage"], true);
    }

    #[test]
    fn test_stream_options_only_when_streaming() {
        // 非流请求不注入 stream_options(部分上游会拒绝该字段)
        let mut body = json!({
            "model": "test",
            "stream": false,
            "messages": [{"role": "user", "content": "hi"}]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        assert!(
            body.get("stream_options").is_none(),
            "非流不应注入 stream_options"
        );

        // stream 缺省 = false(对齐 Anthropic API 语义)→ 不注入
        let mut body2 = json!({
            "model": "test",
            "messages": [{"role": "user", "content": "hi"}]
        });
        convert_to_openai_chat(&mut body2, "gpt").unwrap();
        assert!(
            body2.get("stream_options").is_none(),
            "stream 缺省应按非流处理"
        );
    }

    #[test]
    fn test_image_media_type_default_octet_stream() {
        // media_type 缺省 → application/octet-stream(一致)
        let mut body = json!({
            "model": "test",
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "data": "AAAA"}}
            ]}]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let url = body["messages"][0]["content"][0]["image_url"]["url"]
            .as_str()
            .unwrap();
        assert!(url.starts_with("data:application/octet-stream;base64,AAAA"));
    }

    #[test]
    fn test_image_top_level_url_fallback() {
        // 无 source 时回退顶层 url(一致)
        let mut body = json!({
            "model": "test",
            "messages": [{"role": "user", "content": [
                {"type": "image", "url": "https://example.com/img.png"}
            ]}]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let url = body["messages"][0]["content"][0]["image_url"]["url"]
            .as_str()
            .unwrap();
        assert_eq!(url, "https://example.com/img.png");
    }

    #[test]
    fn test_max_reasoning_effort_downgraded_to_xhigh() {
        // glm-5.1 注册表支持到 xhigh,max 自动降级
        let mut body = json!({
            "model": "test",
            "output_config": {"effort": "max"},
            "thinking": {"type": "adaptive"},
            "messages": [{"role": "user", "content": "test"}]
        });
        let registry = vec![crate::thinking::ModelCapability {
            id: "glm-5.1".into(),
            reasoning_levels: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            force_effort: None,
        }];
        convert_to_openai_chat_with(&mut body, "glm-5.1", &registry).unwrap();
        assert_eq!(body["reasoning_effort"], "xhigh");
    }

    #[test]
    fn test_force_effort_overrides_inbound() {
        // force_effort 固定档:入站 max 不钳到 xhigh,直接改写为 low
        let mut body = json!({
            "model": "test",
            "output_config": {"effort": "max"},
            "thinking": {"type": "adaptive"},
            "messages": [{"role": "user", "content": "test"}]
        });
        let registry = vec![crate::thinking::ModelCapability {
            id: "glm-5.1".into(),
            reasoning_levels: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            force_effort: Some("low".into()),
        }];
        convert_to_openai_chat_with(&mut body, "glm-5.1", &registry).unwrap();
        assert_eq!(body["reasoning_effort"], "low");
    }

    #[test]
    fn test_force_effort_kimi_writes_thinking_shape() {
        // kimi 上游:固定档写 thinking.effort,不发 reasoning_effort
        let mut body = json!({
            "model": "test",
            "output_config": {"effort": "high"},
            "thinking": {"type": "adaptive"},
            "messages": [{"role": "user", "content": "test"}]
        });
        let registry = vec![crate::thinking::ModelCapability {
            id: "kimi-k2.8".into(),
            reasoning_levels: vec!["low".into(), "high".into(), "max".into()],
            force_effort: Some("low".into()),
        }];
        convert_to_openai_chat_with(&mut body, "kimi-k2.8", &registry).unwrap();
        assert_eq!(body["reasoning_effort"], Value::Null);
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["effort"], "low");
    }

    #[test]
    fn test_disabled_clamped_up_keeps_gpt51_sampling() {
        // registry 无 none:disabled 钳到 low,但 GPT-5.1 仍放行 temperature
        let mut body = json!({
            "model": "test",
            "thinking": {"type": "disabled"},
            "temperature": 0.5,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let registry = vec![crate::thinking::ModelCapability {
            id: "gpt-5.1".into(),
            reasoning_levels: vec!["low".into(), "medium".into(), "high".into()],
            force_effort: None,
        }];
        convert_to_openai_chat_with(&mut body, "gpt-5.1", &registry).unwrap();
        assert_eq!(body["reasoning_effort"], "low");
        assert_eq!(body["temperature"], 0.5);
    }

    #[test]
    fn test_real_effort_still_drops_gpt51_sampling() {
        let mut body = json!({
            "model": "test",
            "output_config": {"effort": "medium"},
            "thinking": {"type": "adaptive"},
            "temperature": 0.5,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let registry = vec![crate::thinking::ModelCapability {
            id: "gpt-5.1".into(),
            reasoning_levels: vec!["low".into(), "medium".into(), "high".into()],
            force_effort: None,
        }];
        convert_to_openai_chat_with(&mut body, "gpt-5.1", &registry).unwrap();
        assert_eq!(body["reasoning_effort"], "medium");
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn test_disabled_with_none_in_registry_keeps_none_and_sampling() {
        let mut body = json!({
            "model": "test",
            "thinking": {"type": "disabled"},
            "temperature": 0.3,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let registry = vec![crate::thinking::ModelCapability {
            id: "gpt-5.1".into(),
            reasoning_levels: vec!["none".into(), "low".into(), "high".into()],
            force_effort: None,
        }];
        convert_to_openai_chat_with(&mut body, "gpt-5.1", &registry).unwrap();
        assert_eq!(body["reasoning_effort"], "none");
        assert_eq!(body["temperature"], 0.3);
    }

    #[test]
    fn test_assistant_tool_calls_no_text_omits_content() {
        // Moonshot/部分严格上游:assistant 有 tool_calls 且文本空时,
        // content: "" 会触发 400,必须完全省略 content 键
        let mut body = json!({
            "model": "test",
            "messages": [{
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "t1", "name": "get_weather", "input": {}}
                ]
            }]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        let msg = &msgs[0];
        assert_eq!(msg["role"], "assistant");
        assert!(msg.get("tool_calls").is_some());
        // 关键断言:content 键不存在(非空串)
        assert!(msg.get("content").is_none(), "content 键应被省略");
    }

    #[test]
    fn test_assistant_tool_calls_with_text_keeps_content() {
        let mut body = json!({
            "model": "test",
            "messages": [{
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "Let me check"},
                    {"type": "tool_use", "id": "t1", "name": "search", "input": {}}
                ]
            }]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let msgs = body["messages"].as_array().unwrap();
        let msg = &msgs[0];
        assert!(msg.get("content").is_some());
        let content = msg["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "Let me check");
    }

    #[test]
    fn test_assistant_reasoning_tool_calls_no_text_omits_content() {
        // reasoning_content 不算有效文本,不应阻止 content 省略
        let mut body = json!({
            "model": "test",
            "messages": [{
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "让我思考一下"},
                    {"type": "tool_use", "id": "t1", "name": "calc", "input": {}}
                ]
            }]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let msgs = body["messages"].as_array().unwrap();
        let msg = &msgs[0];
        assert!(msg.get("reasoning_content").is_some());
        assert!(msg.get("tool_calls").is_some());
        assert!(
            msg.get("content").is_none(),
            "仅 reasoning 不阻止 content 省略"
        );
    }

    #[test]
    fn test_tool_pairing_across_system_message() {
        let mut body = json!({
            "model": "test",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "f1", "input": {}},
                    {"type": "tool_use", "id": "t2", "name": "f2", "input": {}}
                ]},
                {"role": "system", "content": "Usage note: 50% remaining"},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t2", "content": "res2"},
                    {"type": "tool_result", "tool_use_id": "t1", "content": "res1"},
                    {"type": "text", "text": "next instruction"}
                ]}
            ]
        });
        convert_to_openai_chat(&mut body, "gpt").unwrap();
        let msgs = body["messages"].as_array().unwrap();
        // 验证时序:
        // 0: assistant(tool_calls: [t1, t2])
        // 1: tool(t1) - 对齐重排到前
        // 2: tool(t2)
        // 3: user(system-reminder) - 延后发射
        // 4: user(next instruction) - 正文
        assert_eq!(msgs.len(), 5);
        assert_eq!(msgs[0]["role"], "assistant");
        assert_eq!(msgs[1]["role"], "tool");
        assert_eq!(msgs[1]["tool_call_id"], "t1");
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[2]["tool_call_id"], "t2");
        assert_eq!(msgs[3]["role"], "user");
        assert!(
            msgs[3]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("<system-reminder>")
        );
        assert_eq!(msgs[4]["role"], "user");
        assert_eq!(msgs[4]["content"][0]["text"], "next instruction");
    }

    fn kimi_k28_registry() -> Vec<crate::thinking::ModelCapability> {
        vec![crate::thinking::ModelCapability {
            id: "kimi-k2.8".into(),
            reasoning_levels: vec!["low".into(), "high".into(), "max".into()],
            force_effort: None,
        }]
    }

    /// 对齐 CPA kimi Applier + normalizeKimiTemperature(8bd67f33):
    /// enabled 写 thinking.type/effort,disabled 写 thinking.type=disabled,
    /// 均删 reasoning_effort;temperature 按 thinking 形状守卫
    #[test]
    fn test_kimi_k28_thinking_shape_and_temperature_guard() {
        let registry = kimi_k28_registry();
        // enabled + temperature=1.0:thinking.type=enabled + effort,temperature 保留
        let mut body = json!({
            "model": "kimi-k2.8",
            "thinking": {"type": "enabled", "budget_tokens": 24576},
            "temperature": 1.0,
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 100
        });
        convert_to_openai_chat_with(&mut body, "kimi-k2.8", &registry).unwrap();
        assert_eq!(body["reasoning_effort"], Value::Null);
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["effort"], "high");
        assert_eq!(body["temperature"], 1.0);

        // enabled + temperature=0.6:守卫删除;budget 8192 → medium 后钳到
        // K2.8 levels [low,high,max],low/high 并列 tie-break 取低(对齐 clampLevel)
        let mut body = json!({
            "model": "kimi-k2.8",
            "thinking": {"type": "enabled", "budget_tokens": 8192},
            "temperature": 0.6,
            "messages": [{"role": "user", "content": "hi"}]
        });
        convert_to_openai_chat_with(&mut body, "kimi-k2.8", &registry).unwrap();
        assert_eq!(body["temperature"], Value::Null);
        assert_eq!(body["thinking"]["effort"], "low");
    }

    #[test]
    fn test_kimi_k28_disabled_thinking_and_temperature() {
        // disabled + temperature=0.6:thinking.type=disabled,temperature 保留
        let mut body = json!({
            "model": "kimi-k2.8",
            "thinking": {"type": "disabled"},
            "temperature": 0.6,
            "messages": [{"role": "user", "content": "hi"}]
        });
        convert_to_openai_chat(&mut body, "kimi-k2.8-code").unwrap();
        assert_eq!(body["reasoning_effort"], Value::Null);
        assert_eq!(body["thinking"]["type"], "disabled");
        assert!(body["thinking"].get("effort").is_none());
        assert_eq!(body["temperature"], 0.6);

        // disabled + temperature=0.7:删除
        let mut body = json!({
            "model": "kimi-k2.8",
            "thinking": {"type": "disabled"},
            "temperature": 0.7,
            "messages": [{"role": "user", "content": "hi"}]
        });
        convert_to_openai_chat(&mut body, "kimi-k2.8").unwrap();
        assert_eq!(body["temperature"], Value::Null);
    }

    #[test]
    fn test_kimi_k28_xhigh_clamp_and_non_kimi_unchanged() {
        // budget 100000 → xhigh,钳到 K2.8 levels [low,high,max] 得 high
        // (对齐 CPA clampLevel 最近距离);无 temperature:守卫不注入不删除
        let mut body = json!({
            "model": "kimi-k2.8",
            "thinking": {"type": "enabled", "budget_tokens": 100000},
            "messages": [{"role": "user", "content": "hi"}]
        });
        convert_to_openai_chat_with(&mut body, "kimi-k2.8", &kimi_k28_registry()).unwrap();
        assert_eq!(body["thinking"]["effort"], "high");
        assert!(body.get("temperature").is_none());

        // 非 kimi 模型行为不变:reasoning_effort 照发,无 thinking 对象
        let mut body = json!({
            "model": "glm-5.1",
            "thinking": {"type": "enabled", "budget_tokens": 8192},
            "temperature": 0.6,
            "messages": [{"role": "user", "content": "hi"}]
        });
        convert_to_openai_chat(&mut body, "glm-5.1").unwrap();
        assert_eq!(body["reasoning_effort"], "medium");
        assert!(body.get("thinking").is_none());
        assert_eq!(body["temperature"], 0.6);
    }

    #[test]
    fn test_sanitize_after_payload_strips_illegal_kimi_temperature() {
        let mut body = json!({
            "model": "kimi/kimi-k3",
            "thinking": {"type": "enabled", "effort": "high"},
            "temperature": 0.2,
            "max_tokens": 32000,
            "tool_stream": true
        });
        sanitize_openai_chat_after_payload(&mut body, "kimi/kimi-k3");
        assert!(body.get("temperature").is_none());
        assert!(body.get("tool_stream").is_none());
        assert_eq!(body["max_tokens"], 32000);
    }

    #[test]
    fn test_sanitize_after_payload_keeps_qwen_glm_tool_stream() {
        for model in ["ZHIPU/GLM-5.3-Flash", "qwen3.8-max", "Qwen-Plus"] {
            let mut body = json!({
                "model": model,
                "temperature": 0.2,
                "tool_stream": true,
                "max_tokens": 32000
            });
            sanitize_openai_chat_after_payload(&mut body, model);
            assert_eq!(body["tool_stream"], true, "{model}");
            assert_eq!(body["temperature"], 0.2, "{model}");
            assert_eq!(body["max_tokens"], 32000, "{model}");
        }
    }

    #[test]
    fn test_sanitize_after_payload_strips_tool_stream_for_doubao() {
        let mut body = json!({
            "model": "doubao-seed-2-1-pro",
            "tool_stream": true,
            "max_tokens": 32000
        });
        sanitize_openai_chat_after_payload(&mut body, "doubao-seed-2-1-pro");
        assert!(body.get("tool_stream").is_none());
        assert_eq!(body["max_tokens"], 32000);
    }

    #[test]
    fn test_sanitize_after_payload_moves_max_tokens_for_gpt5() {
        // convert 已写 MCT 后 payload 又注入 max_tokens:以 payload 覆盖迁到 MCT
        let mut body = json!({
            "model": "gpt-5.2",
            "max_completion_tokens": 1024,
            "max_tokens": 32000,
            "tool_stream": true
        });
        sanitize_openai_chat_after_payload(&mut body, "gpt-5.2");
        assert_eq!(body["max_completion_tokens"], 32000);
        assert!(body.get("max_tokens").is_none());
        assert!(body.get("tool_stream").is_none());
    }
    #[test]
    fn align_reorders_tool_results_after_matching_assistant() {
        let messages = vec![
            json!({"role": "user", "content": "start"}),
            json!({"role": "assistant", "tool_calls": [
                {"id": "call_a", "type": "function"},
                {"id": "call_b", "type": "function"}
            ]}),
            json!({"role": "assistant", "content": "thinking part", "reasoning_content": "step 1"}),
            json!({"role": "user", "content": "system reminder"}),
            json!({"role": "tool", "tool_call_id": "call_b", "content": "res_b"}),
            json!({"role": "tool", "tool_call_id": "call_a", "content": "res_a"}),
            json!({"role": "user", "content": "final prompt"}),
        ];
        let got = align_openai_tool_call_messages(messages);
        assert_eq!(got.len(), 7);
        let roles: Vec<_> = got.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(
            roles,
            [
                "user",
                "assistant",
                "tool",
                "tool",
                "assistant",
                "user",
                "user"
            ]
        );
        assert_eq!(got[2]["tool_call_id"], "call_b");
        assert_eq!(got[3]["tool_call_id"], "call_a");
        assert_eq!(got[4]["reasoning_content"], "step 1");
    }

    #[test]
    fn align_leaves_ambiguous_duplicate_ids_untouched() {
        let messages = vec![
            json!({"role": "assistant", "tool_calls": [{"id": "dup_call"}]}),
            json!({"role": "assistant", "tool_calls": [{"id": "dup_call"}]}),
            json!({"role": "user", "content": "middle"}),
            json!({"role": "tool", "tool_call_id": "dup_call", "content": "res"}),
        ];
        let original = messages.clone();
        let got = align_openai_tool_call_messages(messages);
        assert_eq!(got, original);
    }

    #[test]
    fn align_leaves_orphan_tool_untouched() {
        let messages = vec![
            json!({"role": "user", "content": "start"}),
            json!({"role": "tool", "tool_call_id": "call_orphan", "content": "orphan"}),
        ];
        let original = messages.clone();
        let got = align_openai_tool_call_messages(messages);
        assert_eq!(got, original);
    }

    #[test]
    fn align_noop_when_already_adjacent() {
        let messages = vec![
            json!({"role": "user", "content": "start"}),
            json!({"role": "assistant", "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "f1"}}
            ]}),
            json!({"role": "tool", "tool_call_id": "call_1", "content": "res1"}),
            json!({"role": "assistant", "content": "done"}),
        ];
        let original = messages.clone();
        let got = align_openai_tool_call_messages(messages);
        assert_eq!(got, original);
    }

    #[test]
    fn align_leaves_incomplete_tool_calls_untouched() {
        let messages = vec![
            json!({"role": "assistant", "tool_calls": [{"id": "call_1"}, {"id": "call_2"}]}),
            json!({"role": "user", "content": "middle"}),
            json!({"role": "tool", "tool_call_id": "call_1", "content": "res1"}),
        ];
        let original = messages.clone();
        let got = align_openai_tool_call_messages(messages);
        assert_eq!(got, original);
    }

    #[test]
    fn test_tool_addition_merged_into_tools_and_tool_choice_kept() {
        let mut body = json!({
            "model": "test",
            "tools": [
                {"name": "Read", "description": "old", "input_schema": {"type": "object", "properties": {}}},
                {"name": "Write", "input_schema": {"type": "object", "properties": {}}}
            ],
            "tool_choice": {"type": "tool", "name": "Late"},
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "system", "content": [
                    {"type": "text", "text": "tools changed"},
                    {"type": "tool_addition", "tool": {"type": "tool_definition", "definition": {
                        "name": "Read", "description": "new",
                        "input_schema": {"type": "object", "properties": {}}
                    }}},
                    {"type": "tool_addition", "tool": {"type": "tool_definition", "definition": {
                        "name": "Late", "input_schema": {"type": "object", "properties": {"x": {"type": "string"}}}
                    }}}
                ]}
            ]
        });
        convert_to_openai_chat(&mut body, "doubao-seed-2.0").unwrap();
        let tools = body["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Read", "Write", "Late"]);
        // 同名原地替换
        assert_eq!(tools[0]["function"]["description"], "new");
        assert_eq!(body["tool_choice"]["function"]["name"], "Late");
        // reminder 文本保留
        let msgs = body["messages"].as_array().unwrap();
        assert!(msgs.iter().any(|m| {
            m["content"][0]["text"]
                .as_str()
                .is_some_and(|t| t.contains("tools changed"))
        }));
    }

    #[test]
    fn test_tool_reference_and_removal_ignored_in_chat() {
        let mut body = json!({
            "model": "test",
            "tools": [{"name": "Deferred", "defer_loading": true,
                       "input_schema": {"type": "object", "properties": {}}}],
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "system", "content": [
                    {"type": "tool_addition", "tool": {"type": "tool_reference", "name": "Deferred"}},
                    {"type": "tool_removal", "tool": {"type": "tool_reference", "name": "Deferred"}}
                ]}
            ]
        });
        convert_to_openai_chat(&mut body, "doubao-seed-2.0").unwrap();
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "Deferred");
    }

    #[test]
    fn test_golden_serialized_output_comprehensive() {
        let mut body = json!({
            "model": "claude-opus-4-6",
            "max_tokens": 2048,
            "temperature": 0.25,
            "stream": true,
            "user": "u-golden",
            "thinking": {"type": "enabled", "budget_tokens": 4096},
            "system": [
                {"type": "text", "text": "You are helpful."}
            ],
            "tools": [
                {
                    "name": "Read",
                    "description": "old read",
                    "input_schema": {
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "nested": {"type": "object"}
                        }
                    }
                },
                {
                    "name": "NullReq",
                    "description": "explicit null required",
                    "input_schema": {
                        "type": "object",
                        "properties": {"k": {"type": "string"}},
                        "required": null
                    }
                },
                {
                    "type": "web_search_20250305",
                    "name": "web_search"
                }
            ],
            "tool_choice": {
                "type": "tool",
                "name": "Late",
                "disable_parallel_tool_use": true
            },
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "Inspect these"},
                        {
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": "image/png",
                                "data": "AQID"
                            }
                        },
                        {
                            "type": "document",
                            "title": "doc.pdf",
                            "source": {
                                "type": "base64",
                                "media_type": "application/pdf",
                                "data": "JVBERi0xLjQK"
                            }
                        }
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "step 1"},
                        {"type": "text", "text": "calling two tools"},
                        {"type": "tool_use", "id": "call_a", "name": "Read", "input": {"path": "a.rs"}},
                        {"type": "tool_use", "id": "call_b", "name": "NullReq", "input": {"k": "v"}}
                    ]
                },
                {
                    "role": "system",
                    "content": [
                        {"type": "text", "text": "mid reminder"},
                        {
                            "type": "tool_addition",
                            "tool": {
                                "type": "tool_definition",
                                "definition": {
                                    "name": "Read",
                                    "description": "new read",
                                    "input_schema": {
                                        "type": "object",
                                        "properties": {"path": {"type": "string"}},
                                        "required": ["path"]
                                    }
                                }
                            }
                        },
                        {
                            "type": "tool_addition",
                            "tool": {
                                "type": "tool_definition",
                                "definition": {
                                    "name": "Late",
                                    "description": "late tool",
                                    "input_schema": {
                                        "type": "object",
                                        "properties": {"x": {"type": "number"}}
                                    }
                                }
                            }
                        }
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "call_b",
                            "content": "res_b"
                        },
                        {
                            "type": "tool_result",
                            "tool_use_id": "call_a",
                            "content": [
                                {"type": "text", "text": "res_a"},
                                {
                                    "type": "image",
                                    "source": {
                                        "type": "base64",
                                        "media_type": "image/png",
                                        "data": "BAUG"
                                    }
                                }
                            ]
                        },
                        {"type": "text", "text": "continue"}
                    ]
                }
            ]
        });
        convert_to_openai_chat(&mut body, "gpt-4o").unwrap();
        let serialized = serde_json::to_string(&body).unwrap();
        const EXPECTED: &str = r##"{"model":"gpt-4o","max_tokens":2048,"temperature":0.25,"stream":true,"reasoning_effort":"medium","messages":[{"role":"system","content":[{"type":"text","text":"You are helpful."}]},{"role":"user","content":[{"type":"text","text":"Inspect these"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AQID"}},{"type":"file","file":{"filename":"","file_data":"data:application/pdf;base64,JVBERi0xLjQK"}}]},{"role":"assistant","content":[{"type":"text","text":"calling two tools"}],"reasoning_content":"step 1","tool_calls":[{"id":"call_a","type":"function","function":{"name":"Read","arguments":"{\"path\":\"a.rs\"}"}},{"id":"call_b","type":"function","function":{"name":"NullReq","arguments":"{\"k\":\"v\"}"}}]},{"role":"tool","tool_call_id":"call_a","content":"res_a","name":"Read"},{"role":"tool","tool_call_id":"call_b","content":"res_b","name":"NullReq"},{"role":"user","content":[{"type":"text","text":"<system-reminder>\nmid reminder\n</system-reminder>"}]},{"role":"user","content":[{"type":"text","text":"continue"},{"type":"image_url","image_url":{"url":"data:image/png;base64,BAUG"}}]}],"tools":[{"type":"function","function":{"name":"Read","description":"new read","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}},{"type":"function","function":{"name":"NullReq","description":"explicit null required","parameters":{"type":"object","properties":{"k":{"type":"string"}}}}},{"type":"function","function":{"name":"Late","description":"late tool","parameters":{"type":"object","properties":{"x":{"type":"number"}},"required":[]}}}],"tool_choice":{"type":"function","function":{"name":"Late"}},"parallel_tool_calls":false,"user":"u-golden","stream_options":{"include_usage":true}}"##;
        assert_eq!(serialized, EXPECTED);
    }

    #[test]
    fn test_cc21354_role_system_scrubbing_and_post_normalize_chat() {
        use crate::normalize::{TargetShape, normalize_target_post};

        let mut body = json!({
            "model": "test",
            "system": r#"# Environment
- Claude Code is available as a CLI in the terminal.
- The most recent Claude models are the Claude 5 family.
- Fast mode for Claude Code gives faster output on this session's model.

# Harness
This iteration of Claude is Claude Fable 5.
- Prefer dedicated tools."#,
            "messages": [
                {
                    "role": "system",
                    "content": [
                        {
                            "type": "text",
                            "text": "# Output Style: Concise\nKeep short.\n\n# Concise Style Active\n## Sub\nBrief.\n\nAvailable agent types for the Agent tool:\n- Explore: Read-only\n\n# Environment\nWorking directory: /repo\n\nThe following skills are available for use with the Skill tool:\n- zebra: Z\n- alpha: A\n\nToday\u{2019}s date is 2026-12-22."
                        }
                    ]
                },
                {
                    "role": "system",
                    "content": "The following skills are available for use with the Skill tool:
- zebra: Z
- alpha: A"
                },
                {
                    "role": "system",
                    "content": "Concise output style is active. Remember to follow the specific guidelines for this style."
                },
                {"role": "user", "content": "hi"}
            ]
        });

        convert_to_openai_chat(&mut body, "gpt-4o").unwrap();
        let counts = normalize_target_post(&mut body, TargetShape::OpenAiChat);
        assert!(counts.sort_count >= 1);
        assert!(counts.volatile_count >= 1);

        let msgs = body["messages"].as_array().unwrap();
        // system + 2 scrubbed reminders + user = 4（纯 Concise reminder 消息已丢弃）
        assert_eq!(msgs.len(), 4);

        let sys_text = msgs[0]["content"][0]["text"].as_str().unwrap();
        assert!(!sys_text.contains("# Environment"));
        assert!(!sys_text.contains("This iteration of Claude is"));
        assert!(sys_text.contains("# Harness"));
        assert!(sys_text.contains("- Prefer dedicated tools."));

        let rem_text = msgs[1]["content"][0]["text"].as_str().unwrap();
        assert!(!rem_text.contains("# Output Style: Concise"));
        assert!(!rem_text.contains("# Concise Style Active"));
        assert!(!rem_text.contains("Available agent types"));
        assert!(rem_text.contains("# Environment"));
        assert!(rem_text.contains("Working directory: /repo"));
        let skills_text = msgs[2]["content"][0]["text"].as_str().unwrap();
        assert!(skills_text.find("- alpha: A").unwrap() < skills_text.find("- zebra: Z").unwrap());
        assert!(rem_text.contains("Today's date is 2026-12-22."));
    }

    #[test]
    fn test_claude_target_chat_keeps_native_triggers_and_role_system() {
        let mut body = json!({
            "model": "test",
            "system": "x-anthropic-billing-header: fp=abc\n# Harness\nThis iteration of Claude is Claude Fable 5.",
            "messages": [
                {"role": "system", "content": "# Output Style: Concise\nBe brief.\nConcise output style is active."},
                {"role": "user", "content": "hi"}
            ]
        });
        convert_to_openai_chat(&mut body, "claude-opus-5").unwrap();
        let msgs = body["messages"].as_array().unwrap();
        let sys_text = msgs[0]["content"][0]["text"].as_str().unwrap();
        assert!(!sys_text.contains("x-anthropic-billing-header"));
        assert!(sys_text.contains("This iteration of Claude is Claude Fable 5."));

        let rem_text = msgs[1]["content"][0]["text"].as_str().unwrap();
        assert!(rem_text.contains("# Output Style: Concise"));
        assert!(rem_text.contains("Concise output style is active."));
    }
}
