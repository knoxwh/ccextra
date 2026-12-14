// Anthropic → Gemini 协议转换(对齐 CLIProxyAPI convertClaudeRequestToGemini)

use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::antigravity_tools::antigravity_tool_name_to_upstream;
use super::gemini_schema::{
    clean_json_schema_for_gemini, clean_nested_schema_for_antigravity_claude,
    clean_nested_schema_for_antigravity_tool,
};
use super::is_ignorable_system_text;
use super::message_convert::convert_messages;
use super::tool_sanitize::{sanitize_function_name, sanitized_function_name_map};

/// schema 清洗语义(对齐 CPA:Gemini 直连 vs Antigravity VALIDATED)
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SchemaFlavor {
    Gemini,
    Antigravity,
}

/// 对齐 CPA ClaudeOutputJSONSchema:`output_config.format` 为对象、`type` 去空白后
/// 大小写不敏感等于 `json_schema`、`schema` 为对象时返回 schema
fn claude_output_json_schema(body: &Value) -> Option<&Value> {
    let format = body.pointer("/output_config/format")?.as_object()?;
    let is_json_schema = format
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("json_schema"));
    if !is_json_schema {
        return None;
    }
    format.get("schema").filter(|s| s.is_object())
}

/// 对齐 CPA useAntigravitySchema / requirePlaceholder:
/// Claude VALIDATED 与 gemini-3-pro / gemini-3.1-pro 才补空 schema 占位。
pub fn antigravity_requires_validated_placeholder(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("claude") || lower.contains("gemini-3-pro") || lower.contains("gemini-3.1-pro")
}

/// 转换 Anthropic 请求体为 Gemini 格式
///
/// 返回 (Gemini 请求体, 短名→原名映射)
pub fn convert_to_gemini(body: &Value, upstream_model: &str) -> (Value, HashMap<String, String>) {
    convert_to_gemini_with_registry(body, upstream_model, SchemaFlavor::Gemini, &[])
}

/// 带 schema 语义的转换入口(Antigravity 走 VALIDATED 清洗)
pub fn convert_to_gemini_with(
    body: &Value,
    upstream_model: &str,
    flavor: SchemaFlavor,
) -> (Value, HashMap<String, String>) {
    convert_to_gemini_with_registry(body, upstream_model, flavor, &[])
}

/// 带 reasoning 注册表的 Gemini 转换(HTTP 热重载快照注入;查不到不钳)
pub fn convert_to_gemini_with_registry(
    body: &Value,
    upstream_model: &str,
    flavor: SchemaFlavor,
    registry: &[crate::thinking::ModelCapability],
) -> (Value, HashMap<String, String>) {
    let mut gemini = serde_json::json!({ "contents": [] });
    gemini["model"] = serde_json::json!(upstream_model);

    // 工具定义
    let (short_to_original, original_to_short) = match body.get("tools").and_then(|t| t.as_array())
    {
        Some(tools_arr) => {
            let is_claude_target = upstream_model.to_lowercase().contains("claude");
            let require_ag_placeholder = antigravity_requires_validated_placeholder(upstream_model);
            let (gemini_tools, short_map) = convert_tool_definitions(
                tools_arr,
                flavor,
                is_claude_target,
                require_ag_placeholder,
            );
            if !gemini_tools.is_empty() {
                gemini["tools"] = serde_json::json!([{ "functionDeclarations": gemini_tools }]);
            }
            let orig_map: HashMap<String, String> = short_map
                .iter()
                .map(|(s, o)| (o.clone(), s.clone()))
                .collect();
            (short_map, orig_map)
        }
        None => (HashMap::new(), HashMap::new()),
    };

    // system → systemInstruction(过滤 attribution;Antigravity 一律中和前导 Claude 身份句;
    // 清洗 Claude 触发块压制过度推理)
    let mut system_parts = Vec::new();
    match body.get("system") {
        Some(Value::String(s)) => {
            // 先清洗,再过滤 ignorable 文本
            let cleaned = super::to_openai_responses::strip_claude_system_for_gemini(s);
            let cleaned = if flavor == SchemaFlavor::Antigravity {
                neutralize_claude_identity(&cleaned)
            } else {
                cleaned
            };
            if !cleaned.trim().is_empty() && !is_ignorable_system_text(&cleaned, upstream_model) {
                system_parts.push(serde_json::json!({"text": cleaned.trim()}));
            }
        }
        Some(Value::Array(arr)) => {
            for block in arr {
                if block.get("type").and_then(|t| t.as_str()) != Some("text") {
                    continue;
                }
                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                    let cleaned = super::to_openai_responses::strip_claude_system_for_gemini(text);
                    let cleaned = if flavor == SchemaFlavor::Antigravity {
                        neutralize_claude_identity(&cleaned)
                    } else {
                        cleaned
                    };
                    if !cleaned.trim().is_empty()
                        && !is_ignorable_system_text(&cleaned, upstream_model)
                    {
                        system_parts.push(serde_json::json!({"text": cleaned.trim()}));
                    }
                }
            }
        }
        _ => {}
    }
    if !system_parts.is_empty() {
        // 对齐 CPA:数组形式带 role:"user"
        gemini["systemInstruction"] = serde_json::json!({
            "role": "user",
            "parts": system_parts
        });
    }

    // 消息
    if let Some(messages_arr) = body.get("messages").and_then(|m| m.as_array()) {
        // 对齐 CPA:Antigravity 保留带兼容签名 thinking 块,Gemini 直连全丢
        gemini["contents"] = serde_json::json!(convert_messages(
            messages_arr,
            &original_to_short,
            flavor == SchemaFlavor::Antigravity,
            upstream_model
        ));
    }

    // 对齐 CPA EnsureGeminiLeadingUserContent:切片历史/工具续跑时首 turn 可能为
    // model,Gemini 侧要求 contents 以 user 开头,前置空 user turn。
    // 对齐 CPA DropGeminiTrailingThoughtOnlyContent(a2718314):先剥尾部纯 thought
    // model turn(防 Antigravity「以 model 结尾」400,#6530)。
    // 对齐 CPA EnsureGeminiTrailingUserContent(15d2148b):尾 turn 为 model 时补空
    // user;纯 functionResponse 保留(上游期望模型续写),但 FR 嵌套媒体时仍补
    // (#6524)。Antigravity claude 目标全部跳过(adapter 拒空 text part)。
    // 顺序：Antigravity 对齐 CPA ensureAntigravityGeminiBoundaryUserContent（剥 → 首 → 尾，
    // antigravity_executor.go）；Gemini 直连保持原有「首 → 剥 → 尾」不变。
    let is_claude_target = upstream_model.to_lowercase().contains("claude");
    if let Some(contents) = gemini.get_mut("contents").and_then(|c| c.as_array_mut()) {
        match flavor {
            SchemaFlavor::Antigravity if is_claude_target => {}
            SchemaFlavor::Antigravity => ensure_antigravity_gemini_boundary_user_content(contents),
            SchemaFlavor::Gemini => {
                // 对齐 CPA gemini_executor.go Execute/ExecuteStream（及 vertex 同位置）：外发前
                // SanitizeGeminiRequestThoughtSignatures(body, "contents")，再补边界 user 回合
                super::signature::sanitize_gemini_request_thought_signatures(contents);
                ensure_gemini_boundary_user_content(contents)
            }
        }
    }

    // 生成配置
    let mut generation_config = serde_json::Map::new();
    if let Some(max_tokens) = body.get("max_tokens") {
        generation_config.insert("maxOutputTokens".into(), max_tokens.clone());
    }
    if let Some(temperature) = body.get("temperature") {
        generation_config.insert("temperature".into(), temperature.clone());
    }
    if let Some(top_p) = body.get("top_p") {
        generation_config.insert("topP".into(), top_p.clone());
    }
    if let Some(top_k) = body.get("top_k") {
        generation_config.insert("topK".into(), top_k.clone());
    }
    if let Some(stop) = body.get("stop_sequences") {
        generation_config.insert("stopSequences".into(), stop.clone());
    }
    // output_config.format(json_schema)→ responseMimeType + responseJsonSchema(对齐 CPA
    // 32842348/ac415c08/62c419e0);Gemini 直连 schema 原样下发,Antigravity 由
    // convert_to_antigravity 改名 responseSchema 并按响应 schema 清洗。AG Claude 模型保守不映射
    // (CPA 对 claude-opus/sonnet-5-5 改写进 system 结构化输出,其余 Claude 原生下发
    // responseSchema;两者 ccextra 均未跟,保持原先丢弃)。
    let is_antigravity_claude = flavor == SchemaFlavor::Antigravity && is_claude_target;
    if !is_antigravity_claude && let Some(schema) = claude_output_json_schema(body) {
        generation_config.insert("responseMimeType".into(), "application/json".into());
        generation_config.insert("responseJsonSchema".into(), schema.clone());
    }

    // thinking → thinkingConfig(对齐 CPA 字段名:thinkingBudget / thinkingLevel)
    if let Some(thinking_obj) = body.get("thinking").and_then(|t| t.as_object()) {
        match thinking_obj.get("type").and_then(|t| t.as_str()) {
            Some("enabled") => {
                if let Some(budget) = thinking_obj.get("budget_tokens").and_then(|b| b.as_i64()) {
                    // Gemini 4 不收 thinkingBudget(官方 400 INVALID_ARGUMENT):直连按预算
                    // 映射 LOW/MEDIUM/HIGH(有意偏离 CPA 原样转发);Antigravity 未抓包核实,保持原样
                    if flavor == SchemaFlavor::Gemini && is_gemini_4_model(upstream_model) {
                        if let Some(level) = gemini_4_level_from_budget(budget) {
                            generation_config.insert(
                                "thinkingConfig".into(),
                                serde_json::json!({"thinkingLevel": level}),
                            );
                        }
                    } else {
                        generation_config.insert(
                            "thinkingConfig".into(),
                            serde_json::json!({"thinkingBudget": budget}),
                        );
                    }
                }
            }
            Some("adaptive" | "auto") => {
                // 对齐 CPA:effort 显式给则透传 thinkingLevel;否则按目标模型
                // thinking.max 发 thinkingBudget,查不到再兜底 "high"。
                // Antigravity 无预算表,走 thinkingLevel,并按注册表钳到模型档位
                // (gemini-3.8-flash-high 只认 high,effort=max 不得抬成 max)
                let effort = body
                    .pointer("/output_config/effort")
                    .and_then(|e| e.as_str())
                    .map(|e| e.trim().to_lowercase())
                    .filter(|e| !e.is_empty());

                // 预算表仅 Gemini 直连:max/缺失 → thinkingBudget
                let use_budget_path = flavor == SchemaFlavor::Gemini
                    && (effort.as_deref() == Some("max") || effort.is_none());

                if use_budget_path {
                    if let Some(max_budget) = gemini_thinking_max_budget(upstream_model) {
                        generation_config.insert(
                            "thinkingConfig".into(),
                            serde_json::json!({"thinkingBudget": max_budget}),
                        );
                    } else {
                        generation_config.insert(
                            "thinkingConfig".into(),
                            serde_json::json!({"thinkingLevel": "HIGH"}),
                        );
                    }
                } else {
                    let raw = effort.unwrap_or_else(|| "high".to_string());
                    // 固定 effort 优先(生效范围与 clamp 一致,值不钳制)
                    let clamped = match crate::thinking::forced_effort(upstream_model, registry) {
                        Some(forced) => forced,
                        None => crate::thinking::clamp_effort(&raw, upstream_model, registry),
                    };
                    // Gemini 3 thinkingLevel 白名单;max/xhigh 落到 high
                    let level = match clamped {
                        "minimal" | "low" | "medium" | "high" => clamped,
                        "max" | "xhigh" => "high",
                        _ => "high",
                    };
                    // 对齐 CPA 9dfddd61:generativelanguage 大小写敏感,小写 level 触发
                    // 400 invalid argument;Antigravity 同样大写(对齐 CPA 07dea1d04:
                    // normalizeAntigravityV1InternalThinkingLevelDoc 覆盖所有 v1internal 路由)
                    let level = level.to_uppercase();
                    generation_config.insert(
                        "thinkingConfig".into(),
                        serde_json::json!({"thinkingLevel": level}),
                    );
                }
            }
            _ => {}
        }
    }

    if !generation_config.is_empty() {
        gemini["generationConfig"] = Value::Object(generation_config);
    }

    // tool_choice(对齐 CPA:auto/none/any/tool,名称清洗后与声明一致)
    // strict 工具触发 VALIDATED(对齐 CPA f247e2b0,仅 Gemini 直连;
    // Antigravity 的 VALIDATED 由 claude 模型触发,不随 strict)
    let has_strict_tool = flavor == SchemaFlavor::Gemini
        && body
            .get("tools")
            .and_then(|t| t.as_array())
            .is_some_and(|tools| {
                tools
                    .iter()
                    .any(|t| t.get("strict") == Some(&Value::Bool(true)))
            });
    let tool_choice = body.get("tool_choice").filter(|tc| !tc.is_null());
    if let Some(tool_choice) = tool_choice {
        let (choice_type, choice_name) = match tool_choice {
            Value::Object(obj) => (
                obj.get("type").and_then(|t| t.as_str()).unwrap_or(""),
                obj.get("name").and_then(|n| n.as_str()).unwrap_or(""),
            ),
            Value::String(s) => (s.as_str(), ""),
            _ => ("", ""),
        };
        match choice_type {
            "auto" => {
                let mode = if has_strict_tool { "VALIDATED" } else { "AUTO" };
                gemini["toolConfig"]["functionCallingConfig"]["mode"] = serde_json::json!(mode);
            }
            "none" => {
                gemini["toolConfig"]["functionCallingConfig"]["mode"] = serde_json::json!("NONE");
                // 对齐 CPA 80aa2b1d:tool_choice=none 时保留 tools 声明
                // (mode=NONE 禁调用;删 tools 会断多轮 replay / contextHash)
            }
            "any" => {
                gemini["toolConfig"]["functionCallingConfig"]["mode"] = serde_json::json!("ANY");
            }
            "tool" => {
                gemini["toolConfig"]["functionCallingConfig"]["mode"] = serde_json::json!("ANY");
                if !choice_name.is_empty() {
                    // 用本轮声明的短名;未声明时清洗兜底(对齐 CPA MapSanitizedFunctionName)
                    let gemini_name = original_to_short
                        .get(choice_name)
                        .cloned()
                        .unwrap_or_else(|| sanitize_function_name(choice_name));
                    // 对齐 CPA 6a26e92a:Antigravity tool_choice 冲突名加前缀
                    let upstream_name = if flavor == SchemaFlavor::Antigravity {
                        antigravity_tool_name_to_upstream(&gemini_name)
                    } else {
                        gemini_name
                    };
                    gemini["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"] =
                        serde_json::json!([upstream_name]);
                }
            }
            _ => {}
        }
    } else if has_strict_tool && gemini.get("tools").is_some() {
        // 缺省/null tool_choice + strict 工具 → VALIDATED(对齐 CPA f247e2b0)
        gemini["toolConfig"]["functionCallingConfig"]["mode"] = serde_json::json!("VALIDATED");
    }

    (gemini, short_to_original)
}

/// 对齐 sub2api dd292e3b0:仅中和 system 块开头的 Claude 身份句，保留后续指令。
fn neutralize_claude_identity(text: &str) -> String {
    static OPENER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^[ \t\r\n]*You are (?:a Claude agent, built on Anthropic'?s Claude Agent SDK|Claude Code, Anthropic'?s official CLI for Claude(?:, running within the Claude Agent SDK)?)\.?",
        )
        .unwrap()
    });
    if let Some(matched) = OPENER.find(text) {
        format!("You are an AI agent.{}", &text[matched.end()..])
    } else {
        text.to_string()
    }
}

/// 对齐 CPA registry models.json gemini 节 thinking.max(仅 Gemini 直连目标)
/// 未收录模型返回 None(兜底 thinkingLevel=high)
/// Gemini 4 返回 None:官方不收 thinkingBudget(400),「开到最大」改由 HIGH 表达,
/// 有意不跟 CPA 的 65535
fn gemini_thinking_max_budget(model: &str) -> Option<i64> {
    Some(match model {
        m if is_gemini_4_model(m) => return None,
        "gemini-2.5-flash" | "gemini-2.5-flash-lite" => 24576,
        // 2.5-pro 与 3.x 系列统一 32768
        m if m.starts_with("gemini-") => 32768,
        _ => return None,
    })
}

/// Gemini 4 系列(gemini-4-argon / gemini-4-carbon 等):只认 thinkingLevel
fn is_gemini_4_model(model: &str) -> bool {
    model.trim().to_ascii_lowercase().starts_with("gemini-4")
}

/// Gemini 4 预算 → thinkingLevel:不支持 MINIMAL,关闭/极小抬到 LOW,超高落到 HIGH;
/// auto(-1)/非法值返回 None(不发 thinkingConfig,交上游默认)
fn gemini_4_level_from_budget(budget: i64) -> Option<&'static str> {
    use crate::thinking::Level;
    match crate::thinking::budget_to_level(budget)? {
        Level::None | Level::Minimal | Level::Low => Some("LOW"),
        Level::Medium => Some("MEDIUM"),
        Level::High | Level::XHigh | Level::Max => Some("HIGH"),
        Level::Auto => None,
    }
}

/// 对齐 CPA contentHasFunctionResponse:content turn 是否含 functionResponse part
fn content_has_function_response(content: &Value) -> bool {
    content
        .get("parts")
        .and_then(|p| p.as_array())
        .is_some_and(|parts| {
            parts.iter().any(|part| {
                part.get("functionResponse").is_some() || part.get("function_response").is_some()
            })
        })
}

/// 对齐 CPA contentHasFunctionResponseMedia:functionResponse 是否嵌套
/// inlineData/fileData(驼峰/蛇形皆认)
fn content_has_function_response_media(content: &Value) -> bool {
    content
        .get("parts")
        .and_then(|p| p.as_array())
        .is_some_and(|parts| {
            parts.iter().any(|part| {
                let fr = part
                    .get("functionResponse")
                    .or_else(|| part.get("function_response"));
                fr.and_then(|f| f.get("parts"))
                    .and_then(|p| p.as_array())
                    .is_some_and(|nested| {
                        nested.iter().any(|n| {
                            n.get("inlineData").is_some()
                                || n.get("inline_data").is_some()
                                || n.get("fileData").is_some()
                                || n.get("file_data").is_some()
                        })
                    })
            })
        })
}

/// 对齐 CPA contentIsThoughtOnlyModelTurn:model/assistant turn 仅含 thought parts
fn content_is_thought_only_model_turn(content: &Value) -> bool {
    let role = content.get("role").and_then(|r| r.as_str()).unwrap_or("");
    if role != "model" && role != "assistant" {
        return false;
    }
    let Some(parts) = content.get("parts").and_then(|p| p.as_array()) else {
        return false;
    };
    if parts.is_empty() {
        return false;
    }
    parts.iter().all(|part| {
        part.get("thought")
            .and_then(|t| t.as_bool())
            .unwrap_or(false)
            && part.get("functionCall").is_none()
            && part.get("functionResponse").is_none()
            && part.get("function_response").is_none()
    })
}

/// Gemini 直连：首 turn 为 model 时前置空 user;剥尾部纯 thought model turn;尾 model turn
/// 补空 user(ccextra 既有顺序,不随 AG 对齐改动)。
pub(crate) fn ensure_gemini_boundary_user_content(contents: &mut Vec<Value>) {
    ensure_gemini_leading_user_content(contents);
    drop_gemini_trailing_thought_only_content(contents);
    ensure_gemini_trailing_user_content(contents);
}

/// Antigravity 非 Claude 目标(对齐 CPA ensureAntigravityGeminiBoundaryUserContent):
/// 先 DropGeminiTrailingThoughtOnlyContent,再 EnsureGeminiBoundaryUserContent(首 → 尾)。
/// 转换器与 AG replay prepare 之后共用。
pub(crate) fn ensure_antigravity_gemini_boundary_user_content(contents: &mut Vec<Value>) {
    drop_gemini_trailing_thought_only_content(contents);
    ensure_gemini_leading_user_content(contents);
    ensure_gemini_trailing_user_content(contents);
}

/// 对齐 CPA EnsureGeminiLeadingUserContent:首 turn 为 model 时前置空 user
fn ensure_gemini_leading_user_content(contents: &mut Vec<Value>) {
    if contents
        .first()
        .and_then(|c| c.get("role"))
        .and_then(|r| r.as_str())
        == Some("model")
    {
        contents.insert(
            0,
            serde_json::json!({"role": "user", "parts": [{"text": ""}]}),
        );
    }
}

/// 对齐 CPA DropGeminiTrailingThoughtOnlyContent:剥尾部纯 thought model turn,至少留 1
fn drop_gemini_trailing_thought_only_content(contents: &mut Vec<Value>) {
    while contents.len() > 1 && content_is_thought_only_model_turn(contents.last().unwrap()) {
        contents.pop();
    }
}

/// 对齐 CPA EnsureGeminiTrailingUserContent(15d2148b):尾 model turn 补空 user;
/// 纯 FR 不补,FR 嵌套媒体仍补
fn ensure_gemini_trailing_user_content(contents: &mut Vec<Value>) {
    let trailing_is_model = contents
        .last()
        .and_then(|c| c.get("role"))
        .and_then(|r| r.as_str())
        .is_some_and(|role| role == "model" || role == "assistant");
    if !trailing_is_model {
        return;
    }
    let last = contents.last().unwrap();
    if content_has_function_response(last) && !content_has_function_response_media(last) {
        return;
    }
    contents.push(serde_json::json!({"role": "user", "parts": [{"text": ""}]}));
}

/// 转换工具定义: Anthropic tools → Gemini functionDeclarations
///
/// 对齐 CPA:input_schema 深度清洗后以 parametersJsonSchema 承载,
/// 工具级多余字段(strict/input_examples/type/cache_control 等)不重建即丢弃,
/// web_search 服务端工具剥离(对齐 CPA:无 input_schema 自然排除)
///
/// 返回 (转换后的定义数组, 短名→原名映射)
/// `is_claude_target`:Antigravity Claude 时展平 parameters 多分支 anyOf/oneOf(对齐 CPA 5efe9758)
/// `require_ag_placeholder`:对齐 CPA requirePlaceholder(claude / gemini-3-pro / gemini-3.1-pro)
pub fn convert_tool_definitions(
    tools: &[Value],
    flavor: SchemaFlavor,
    is_claude_target: bool,
    require_ag_placeholder: bool,
) -> (Vec<Value>, HashMap<String, String>) {
    let mut gemini_tools = Vec::new();
    let mut short_to_original = HashMap::new();

    // 先收集原名,一次性构建映射(对齐 CPA SanitizedFunctionNameMap:
    // 重名共享映射,撞车加确定性 hash 后缀)
    let names: Vec<&str> = tools
        .iter()
        .filter(|t| {
            !super::is_web_search_tool_type(t.get("type").and_then(|x| x.as_str()).unwrap_or(""))
        })
        .filter_map(|t| t["name"].as_str())
        .filter(|n| !n.is_empty())
        .collect();
    let original_to_short = sanitized_function_name_map(&names);

    let mut seen_originals = HashSet::new();
    for tool in tools {
        // 服务端 web_search 工具剥离(对齐 CPA web_search.go 判定)
        if super::is_web_search_tool_type(tool.get("type").and_then(|t| t.as_str()).unwrap_or("")) {
            continue;
        }
        let original_name = tool["name"].as_str().unwrap_or("");
        if original_name.is_empty() {
            continue;
        }
        // 完全重名的声明去重(对齐 CPA DeduplicateFunctionDeclarations)
        if !seen_originals.insert(original_name.to_string()) {
            continue;
        }
        let short_name = original_to_short
            .get(original_name)
            .cloned()
            .unwrap_or_else(|| sanitize_function_name(original_name));

        // 对齐 CPA 6a26e92a:Antigravity 冲突工具名加 external_ 前缀
        let upstream_name = if flavor == SchemaFlavor::Antigravity {
            antigravity_tool_name_to_upstream(&short_name)
        } else {
            short_name.clone()
        };

        let mut gemini_tool = serde_json::json!({ "name": upstream_name });
        if let Some(desc) = tool.get("description") {
            gemini_tool["description"] = desc.clone();
        }
        if let Some(input_schema) = tool.get("input_schema") {
            let mut schema = match flavor {
                SchemaFlavor::Gemini => clean_json_schema_for_gemini(input_schema),
                // 对齐 CPA 5efe9758:仅 AG+claude 参数 schema 展平多分支 union
                SchemaFlavor::Antigravity if is_claude_target => {
                    clean_nested_schema_for_antigravity_claude(input_schema)
                }
                SchemaFlavor::Antigravity => {
                    clean_nested_schema_for_antigravity_tool(input_schema, require_ag_placeholder)
                }
            };

            // 对齐 CPA f051442:Terminal 工具剥离 description 参数(防 Gemini 误填自然语言)
            if is_terminal_tool(original_name) {
                strip_description_param(&mut schema);
            }

            gemini_tool["parametersJsonSchema"] = schema;
        }

        gemini_tools.push(gemini_tool);
        short_to_original.insert(short_name, original_name.to_string());
    }

    (gemini_tools, short_to_original)
}

/// 识别 Terminal / Shell 工具(对齐 CPA is_shell_or_terminal_tool)
fn is_terminal_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "shell"
            | "bash"
            | "local_shell"
            | "local_shell_call"
            | "powershell"
            | "pwsh"
            | "terminal"
            | "cmd"
            | "run_command"
            | "execute_command"
    )
}

/// 从 schema properties/required 移除 description 字段(对齐 CPA f051442)
fn strip_description_param(schema: &mut Value) {
    if let Some(props) = schema.pointer_mut("/properties")
        && let Some(obj) = props.as_object_mut()
    {
        obj.remove("description");
    }
    if let Some(required) = schema.pointer_mut("/required")
        && let Some(arr) = required.as_array_mut()
    {
        arr.retain(|v| v.as_str() != Some("description"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_convert_to_gemini_basic() {
        let anthropic = json!({
            "model": "claude-opus-5",
            "max_tokens": 4096,
            "messages": [{"role": "user", "content": "Hello"}]
        });
        let (gemini, short_map) = convert_to_gemini(&anthropic, "gemini-2.0");

        assert_eq!(gemini["model"], "gemini-2.0");
        assert_eq!(gemini["contents"].as_array().unwrap().len(), 1);
        assert_eq!(gemini["generationConfig"]["maxOutputTokens"], 4096);
        assert!(short_map.is_empty());
    }

    #[test]
    fn test_convert_to_gemini_prepends_empty_user_turn_for_model_first() {
        let anthropic = json!({
            "model": "m", "max_tokens": 100,
            "messages": [
                {"role": "assistant", "content": [{"type": "text", "text": "resume"}]},
                {"role": "user", "content": "continue"}
            ]
        });
        let (gemini, _) = convert_to_gemini(&anthropic, "gemini-2.0");
        let contents = gemini["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[0]["parts"][0]["text"], "");
        assert_eq!(contents[1]["role"], "model");
    }

    #[test]
    fn test_convert_to_antigravity_claude_skips_empty_user_turn() {
        let anthropic = json!({
            "model": "m", "max_tokens": 100,
            "messages": [{"role": "assistant", "content": [{"type": "text", "text": "resume"}]}]
        });
        let (gemini, _) =
            convert_to_gemini_with(&anthropic, "claude-opus-5", SchemaFlavor::Antigravity);
        let contents = gemini["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 1);
        assert_eq!(contents[0]["role"], "model");
    }

    #[test]
    fn test_convert_to_gemini_sampling_params() {
        let anthropic = json!({
            "model": "m", "max_tokens": 100, "temperature": 0.5, "top_p": 0.9, "top_k": 40,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let (gemini, _) = convert_to_gemini(&anthropic, "gemini-2.0");
        let gc = &gemini["generationConfig"];
        assert_eq!(gc["temperature"], 0.5);
        assert_eq!(gc["topP"], 0.9);
        assert_eq!(gc["topK"], 40);
    }

    #[test]
    fn test_convert_to_gemini_system_filters_attribution_and_claude_identity() {
        let anthropic = json!({
            "model": "m", "max_tokens": 100,
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: abc"},
                {"type": "text", "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."},
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK."},
                {"type": "text", "text": "You are helpful"}
            ],
            "messages": [{"role": "user", "content": "hi"}]
        });
        let (gemini, _) = convert_to_gemini(&anthropic, "gemini-2.0");
        let parts = gemini["systemInstruction"]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["text"], "You are helpful");
        assert_eq!(gemini["systemInstruction"]["role"], "user");
    }

    #[test]
    fn test_convert_to_antigravity_neutralizes_all_claude_identities() {
        let anthropic = json!({
            "model": "m", "max_tokens": 100,
            "system": [
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK. Solve bugs."},
            ],
            "messages": [{"role": "user", "content": "hi"}]
        });
        let (gemini, _) =
            convert_to_gemini_with(&anthropic, "gemini-2.5-pro", SchemaFlavor::Antigravity);
        let parts = gemini["systemInstruction"]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["text"], "You are an AI agent. Solve bugs.");
    }

    #[test]
    fn test_convert_to_gemini_system_attribution_line_keeps_rest() {
        // 对齐 sub2api be4a4990:归属行与指令同块只删行,不丢整块
        let anthropic = json!({
            "model": "m", "max_tokens": 100,
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: abc\nKeep these instructions."}
            ],
            "messages": [{"role": "user", "content": "hi"}]
        });
        let (gemini, _) = convert_to_gemini(&anthropic, "gemini-2.0");
        let parts = gemini["systemInstruction"]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["text"], "Keep these instructions.");
    }

    #[test]
    fn test_convert_to_gemini_strips_claude_triggers() {
        // Gemini 上游清洗 system:剥离 identity/response_style,保留 Memory/Language
        let anthropic = json!({
            "model": "m", "max_tokens": 100,
            "system": r#"
<identity>You are Claude</identity>

# Memory
Memory path: /home/.claude/memory

# Language
Always respond in zh-CN.

<response_style>
Be very verbose.
</response_style>

IMPORTANT: Assist with authorized security testing.
"#,
            "messages": [{"role": "user", "content": "test"}]
        });
        let (gemini, _) = convert_to_gemini(&anthropic, "gemini-2.0");

        let parts = gemini["systemInstruction"]["parts"].as_array().unwrap();
        let combined_text = parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");

        // 保留的块
        assert!(combined_text.contains("# Memory"));
        assert!(combined_text.contains("Memory path: /home/.claude/memory"));
        assert!(combined_text.contains("# Language"));
        assert!(combined_text.contains("zh-CN"));

        // 剥离的块
        assert!(!combined_text.contains("<identity>"));
        assert!(!combined_text.contains("You are Claude"));
        assert!(!combined_text.contains("<response_style>"));
        assert!(!combined_text.contains("Be very verbose"));
        assert!(!combined_text.contains("IMPORTANT: Assist with authorized security testing"));
    }

    #[test]
    fn test_convert_to_antigravity_claude_neutralizes_identity() {
        // AG Claude 与 AG Gemini 同处理:前导身份句中和为 You are an AI agent.
        let anthropic = json!({
            "model": "m", "max_tokens": 100,
            "system": [
                {"type": "text", "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."},
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude. Solve bugs."},
                {"type": "text", "text": "You are helpful"}
            ],
            "messages": [{"role": "user", "content": "hi"}]
        });
        let (gemini, _) =
            convert_to_gemini_with(&anthropic, "claude-opus-5", SchemaFlavor::Antigravity);
        let parts = gemini["systemInstruction"]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0]["text"], "You are an AI agent.");
        assert_eq!(parts[1]["text"], "You are an AI agent. Solve bugs.");
        assert_eq!(parts[2]["text"], "You are helpful");
    }

    #[test]
    fn test_convert_to_gemini_system_omitted_when_all_filtered() {
        let anthropic = json!({
            "model": "m", "max_tokens": 100,
            "system": [
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."}
            ],
            "messages": [{"role": "user", "content": "hi"}]
        });
        let (gemini, _) = convert_to_gemini(&anthropic, "gemini-2.0");
        assert!(gemini.get("systemInstruction").is_none());
    }

    #[test]
    fn test_convert_to_gemini_thinking_enabled() {
        let anthropic = json!({
            "model": "m", "max_tokens": 1000,
            "thinking": {"type": "enabled", "budget_tokens": 512},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let (gemini, _) = convert_to_gemini(&anthropic, "gemini-2.0");
        // 对齐 CPA:thinkingBudget(int),非 budgetTokens/type
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            512
        );
        assert!(
            gemini["generationConfig"]["thinkingConfig"]
                .get("type")
                .is_none()
        );
    }

    #[test]
    fn test_convert_to_gemini_thinking_adaptive() {
        let anthropic = json!({
            "model": "m", "max_tokens": 1000,
            "thinking": {"type": "adaptive"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        // 对齐 CPA:无 effort 时已知模型发 thinkingBudget=max
        let (gemini, _) = convert_to_gemini(&anthropic, "gemini-2.5-pro");
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            32768
        );
        // 未知模型兜底 thinkingLevel=HIGH(对齐 CPA 9dfddd61:直连大小写敏感)
        let (gemini, _) = convert_to_gemini(&anthropic, "unknown-model");
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "HIGH"
        );
        // 显式 effort 透传
        let mut with_effort = anthropic;
        with_effort["output_config"] = json!({"effort": "LOW"});
        let (gemini, _) = convert_to_gemini(&with_effort, "gemini-2.5-pro");
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "LOW"
        );
        with_effort["output_config"] = json!({"effort": "bogus"});
        let (gemini, _) = convert_to_gemini(&with_effort, "gemini-2.5-pro");
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "HIGH"
        );
    }

    #[test]
    fn test_convert_to_gemini_thinking_effort_max() {
        // effort="max" 应走预算表 → thinkingBudget,不发 thinkingLevel="max"
        let anthropic = json!({
            "model": "m", "max_tokens": 1000,
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "max"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let (gemini, _) = convert_to_gemini(&anthropic, "gemini-3.8");
        // 3.x 模型预算表返回 32768
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            32768
        );
        assert!(
            gemini["generationConfig"]["thinkingConfig"]
                .get("thinkingLevel")
                .is_none()
        );
    }

    #[test]
    fn test_convert_to_gemini_4_adaptive_and_max_use_high_level() {
        // Gemini 4 不收 thinkingBudget:adaptive 无 effort / effort=max 走 HIGH 兜底
        for model in ["gemini-4-argon", "gemini-4-carbon"] {
            for effort in [None, Some("max")] {
                let mut anthropic = json!({
                    "model": "m", "max_tokens": 1000,
                    "thinking": {"type": "adaptive"},
                    "messages": [{"role": "user", "content": "hi"}]
                });
                if let Some(effort) = effort {
                    anthropic["output_config"] = json!({"effort": effort});
                }
                let (gemini, _) = convert_to_gemini(&anthropic, model);
                let cfg = &gemini["generationConfig"]["thinkingConfig"];
                assert!(cfg.get("thinkingBudget").is_none(), "{model} {effort:?}");
                assert_eq!(cfg["thinkingLevel"], "HIGH", "{model} {effort:?}");
            }
        }
    }

    #[test]
    fn test_convert_to_gemini_4_enabled_budget_maps_to_level() {
        // Gemini 直连 enabled+budget_tokens:Gemini 4 映射档位(无 MINIMAL),不发预算
        for model in ["gemini-4-argon", "gemini-4-carbon"] {
            for (budget, level) in [
                (512, Some("LOW")),
                (1024, Some("LOW")),
                (4096, Some("MEDIUM")),
                (24576, Some("HIGH")),
                (31999, Some("HIGH")),
                (128000, Some("HIGH")),
                (-1, None),
            ] {
                let anthropic = json!({
                    "model": "m", "max_tokens": 1000,
                    "thinking": {"type": "enabled", "budget_tokens": budget},
                    "messages": [{"role": "user", "content": "hi"}]
                });
                let (gemini, _) = convert_to_gemini(&anthropic, model);
                let cfg = gemini["generationConfig"].get("thinkingConfig");
                match level {
                    Some(level) => {
                        let cfg = cfg.expect("应有 thinkingConfig");
                        assert!(cfg.get("thinkingBudget").is_none(), "{model} {budget}");
                        assert_eq!(cfg["thinkingLevel"], level, "{model} {budget}");
                    }
                    None => assert!(cfg.is_none(), "{model} {budget}"),
                }
            }
        }
    }

    #[test]
    fn test_convert_to_antigravity_gemini_4_thinking_unchanged() {
        // Antigravity:adaptive 走大写 thinkingLevel(对齐 CPA 07dea1d04);enabled 预算原样转发(未抓包,暂不改)
        let adaptive = json!({
            "model": "m", "max_tokens": 1000,
            "thinking": {"type": "adaptive"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let (gemini, _) =
            convert_to_gemini_with(&adaptive, "gemini-4-argon-high", SchemaFlavor::Antigravity);
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "HIGH"
        );
        let enabled = json!({
            "model": "m", "max_tokens": 1000,
            "thinking": {"type": "enabled", "budget_tokens": 4096},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let (gemini, _) =
            convert_to_gemini_with(&enabled, "gemini-4-argon-high", SchemaFlavor::Antigravity);
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            4096
        );
    }

    #[test]
    fn test_convert_to_antigravity_thinking_level_uppercase() {
        // 对齐 CPA 07dea1d04:v1internal 全路由把小写 thinkingLevel 归一为大写
        let body = |effort: &str| {
            json!({
                "model": "m", "max_tokens": 1000,
                "thinking": {"type": "adaptive"},
                "output_config": {"effort": effort},
                "messages": [{"role": "user", "content": "hi"}]
            })
        };
        let (gemini, _) = convert_to_gemini_with(
            &body("high"),
            "gemini-3.8-flash-high",
            SchemaFlavor::Antigravity,
        );
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "HIGH"
        );
        // 注册表未收录的模型不钳制,medium 原档位大写
        let (gemini, _) = convert_to_gemini_with(
            &body("medium"),
            "gemini-x-unknown",
            SchemaFlavor::Antigravity,
        );
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "MEDIUM"
        );
    }

    #[test]
    fn test_convert_to_gemini_appends_trailing_user_turn() {
        // 对齐 CPA 5dc428f3:尾 turn 为 model 时补空 user turn
        let anthropic = json!({
            "model": "m", "max_tokens": 100,
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "hello"}
            ]
        });
        let (gemini, _) = convert_to_gemini(&anthropic, "gemini-2.5-pro");
        let contents = gemini["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[2]["role"], "user");
        assert_eq!(contents[2]["parts"][0]["text"], "");

        // Antigravity claude 目标跳过(adapter 拒空 text part)
        let (gemini, _) =
            convert_to_gemini_with(&anthropic, "claude-opus-5", SchemaFlavor::Antigravity);
        assert_eq!(gemini["contents"].as_array().unwrap().len(), 2);

        // Antigravity 非 claude 目标同样补齐(跳过条件只限 claude 目标,不限 flavor)
        let (gemini, _) = convert_to_gemini_with(
            &anthropic,
            "gemini-3.8-flash-high",
            SchemaFlavor::Antigravity,
        );
        let contents = gemini["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[2]["role"], "user");
        assert_eq!(contents[2]["parts"][0]["text"], "");
    }

    #[test]
    fn test_convert_to_gemini_keeps_trailing_function_response_turn() {
        // 尾 turn 含纯 functionResponse 时不补空 user turn(上游期望模型续写)
        let anthropic = json!({
            "model": "m", "max_tokens": 100,
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "Read", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "ok"}
                ]}
            ]
        });
        let (gemini, _) = convert_to_gemini(&anthropic, "gemini-2.5-pro");
        let contents = gemini["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[2]["role"], "user");
        assert!(contents[2]["parts"][0].get("functionResponse").is_some());
    }

    #[test]
    fn test_drop_trailing_thought_only_model_turns() {
        // 对齐 CPA a2718314:尾部纯 thought model turn 先剥再决定是否补空 user
        let anthropic = json!({
            "model": "m", "max_tokens": 100,
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "only thoughts"}
                ]}
            ]
        });
        let (gemini, _) = convert_to_gemini_with(
            &anthropic,
            "gemini-3.8-flash-high",
            SchemaFlavor::Antigravity,
        );
        let contents = gemini["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 1);
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[0]["parts"][0]["text"], "hi");
    }

    #[test]
    fn test_keeps_trailing_model_turn_with_visible_text() {
        // 含真实文本的 model turn 不剥,仍补空 user
        let anthropic = json!({
            "model": "m", "max_tokens": 100,
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "reason"},
                    {"type": "text", "text": "answer"}
                ]}
            ]
        });
        let (gemini, _) = convert_to_gemini_with(
            &anthropic,
            "gemini-3.8-flash-high",
            SchemaFlavor::Antigravity,
        );
        let contents = gemini["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(contents[1]["parts"][0]["thought"], true);
        assert_eq!(contents[1]["parts"][1]["text"], "answer");
        assert_eq!(contents[2]["role"], "user");
        assert_eq!(contents[2]["parts"][0]["text"], "");
    }

    #[test]
    fn test_ensure_trailing_user_for_model_function_response_with_media() {
        // 对齐 CPA 15d2148b:model 角色 FR 嵌套媒体时仍补空 user
        let mut contents = vec![
            json!({"role": "model", "parts": [{"functionCall": {"name": "view_image"}}]}),
            json!({
                "role": "model",
                "parts": [{
                    "functionResponse": {
                        "name": "view_image",
                        "response": {"result": ""},
                        "parts": [{"inlineData": {"mimeType": "image/png", "data": "AAAA"}}]
                    }
                }]
            }),
        ];
        ensure_gemini_trailing_user_content(&mut contents);
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[2]["role"], "user");
        assert_eq!(contents[2]["parts"][0]["text"], "");

        // 纯 FR 不补
        let mut pure_fr = vec![json!({
            "role": "model",
            "parts": [{"functionResponse": {"name": "Read", "response": {"result": "ok"}}}]
        })];
        ensure_gemini_trailing_user_content(&mut pure_fr);
        assert_eq!(pure_fr.len(), 1);

        // user 角色 FR+媒体不变(末角色非 model)
        let mut user_fr_media = vec![json!({
            "role": "user",
            "parts": [{
                "functionResponse": {
                    "name": "view_image",
                    "response": {"result": ""},
                    "parts": [{"inlineData": {"mimeType": "image/png", "data": "AAAA"}}]
                }
            }]
        })];
        ensure_gemini_trailing_user_content(&mut user_fr_media);
        assert_eq!(user_fr_media.len(), 1);
    }

    #[test]
    fn test_content_has_function_response_media_detects_nested() {
        let with_media = json!({
            "role": "user",
            "parts": [{
                "functionResponse": {
                    "parts": [{"inlineData": {"mimeType": "image/png", "data": "AAAA"}}]
                }
            }]
        });
        assert!(content_has_function_response_media(&with_media));

        let with_file = json!({
            "parts": [{
                "functionResponse": {
                    "parts": [{"file_data": {"mime_type": "image/png", "file_uri": "gs://b/a.png"}}]
                }
            }]
        });
        assert!(content_has_function_response_media(&with_file));

        let plain = json!({
            "parts": [{"functionResponse": {"name": "Read", "response": {"result": "ok"}}}]
        });
        assert!(!content_has_function_response_media(&plain));
    }

    fn adaptive_max_body() -> Value {
        json!({
            "model": "m", "max_tokens": 1000,
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "max"},
            "messages": [{"role": "user", "content": "hi"}]
        })
    }

    #[test]
    fn test_antigravity_clamps_effort_max_to_high_sku() {
        // high SKU 注册表只认 high,effort=max 不得抬成其他
        let registry = vec![crate::thinking::ModelCapability {
            id: "gemini-3.8-flash-high".into(),
            reasoning_levels: vec!["high".into()],
            force_effort: None,
            max_completion_tokens: None,
        }];
        let (gemini, _) = convert_to_gemini_with_registry(
            &adaptive_max_body(),
            "gemini-3.8-flash-high",
            SchemaFlavor::Antigravity,
            &registry,
        );
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "HIGH"
        );
        assert!(
            gemini["generationConfig"]["thinkingConfig"]
                .get("thinkingBudget")
                .is_none()
        );
    }

    #[test]
    fn test_antigravity_default_effort_clamps_to_high_sku() {
        // 无 output_config.effort 时 CPA 缺省 high,再按 SKU 钳制
        let anthropic = json!({
            "model": "m", "max_tokens": 1000,
            "thinking": {"type": "adaptive"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let (gemini, _) = convert_to_gemini_with(
            &anthropic,
            "gemini-3.8-flash-high",
            SchemaFlavor::Antigravity,
        );
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "HIGH"
        );
    }

    #[test]
    fn test_antigravity_force_effort_overrides_inbound() {
        // force_effort 固定档:入站 max 不按 SKU 钳,直接改写为 low
        let registry = vec![crate::thinking::ModelCapability {
            id: "gemini-3.8-flash-high".into(),
            reasoning_levels: vec!["high".into()],
            force_effort: Some("low".into()),
            max_completion_tokens: None,
        }];
        let (gemini, _) = convert_to_gemini_with_registry(
            &adaptive_max_body(),
            "gemini-3.8-flash-high",
            SchemaFlavor::Antigravity,
            &registry,
        );
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "LOW"
        );
    }

    #[test]
    fn test_convert_to_gemini_tool_choice() {
        let base = |tc: Value| {
            json!({
                "model": "m", "max_tokens": 100,
                "tool_choice": tc,
                "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
                "messages": [{"role": "user", "content": "hi"}]
            })
        };
        let (g, _) = convert_to_gemini(&base(json!({"type": "none"})), "m");
        assert_eq!(g["toolConfig"]["functionCallingConfig"]["mode"], "NONE");
        // Gemini 直连与 Antigravity 均保留工具声明(对齐 CPA 80aa2b1d)
        assert!(g.get("tools").is_some());

        let (g, _) = convert_to_gemini_with(
            &base(json!({"type": "none"})),
            "gemini-3.8-flash-high",
            SchemaFlavor::Antigravity,
        );
        assert_eq!(g["toolConfig"]["functionCallingConfig"]["mode"], "NONE");
        assert!(g.get("tools").is_some());
        assert_eq!(g["tools"][0]["functionDeclarations"][0]["name"], "Read");

        let (g, _) = convert_to_gemini(&base(json!({"type": "tool", "name": "Read"})), "m");
        assert_eq!(g["toolConfig"]["functionCallingConfig"]["mode"], "ANY");
        assert_eq!(
            g["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"][0],
            "Read"
        );
    }

    #[test]
    fn test_strict_tool_maps_to_validated_mode() {
        // 对齐 CPA f247e2b0:strict 工具 + auto/缺省 tool_choice → VALIDATED(仅 Gemini 直连)
        let strict_base = |tc: Value| {
            json!({
                "model": "m", "max_tokens": 100,
                "tool_choice": tc,
                "tools": [{"name": "Read", "strict": true, "input_schema": {"type": "object"}}],
                "messages": [{"role": "user", "content": "hi"}]
            })
        };

        // 显式 auto + strict → VALIDATED
        let (g, _) = convert_to_gemini(&strict_base(json!({"type": "auto"})), "m");
        assert_eq!(
            g["toolConfig"]["functionCallingConfig"]["mode"],
            "VALIDATED"
        );

        // 缺省 tool_choice + strict → VALIDATED
        let mut no_choice = strict_base(json!({"type": "auto"}));
        no_choice.as_object_mut().unwrap().remove("tool_choice");
        let (g, _) = convert_to_gemini(&no_choice, "m");
        assert_eq!(
            g["toolConfig"]["functionCallingConfig"]["mode"],
            "VALIDATED"
        );

        // null tool_choice + strict → VALIDATED
        let (g, _) = convert_to_gemini(&strict_base(Value::Null), "m");
        assert_eq!(
            g["toolConfig"]["functionCallingConfig"]["mode"],
            "VALIDATED"
        );

        // none/any 不受 strict 影响
        let (g, _) = convert_to_gemini(&strict_base(json!({"type": "none"})), "m");
        assert_eq!(g["toolConfig"]["functionCallingConfig"]["mode"], "NONE");
        let (g, _) = convert_to_gemini(&strict_base(json!({"type": "any"})), "m");
        assert_eq!(g["toolConfig"]["functionCallingConfig"]["mode"], "ANY");

        // strict:false → AUTO
        let mut not_strict = strict_base(json!({"type": "auto"}));
        not_strict["tools"][0]["strict"] = json!(false);
        let (g, _) = convert_to_gemini(&not_strict, "m");
        assert_eq!(g["toolConfig"]["functionCallingConfig"]["mode"], "AUTO");

        // Antigravity 不随 strict 触发(VALIDATED 由 claude 模型决定)
        let (g, _) = convert_to_gemini_with(
            &strict_base(json!({"type": "auto"})),
            "gemini-3.8-flash",
            SchemaFlavor::Antigravity,
        );
        assert_eq!(g["toolConfig"]["functionCallingConfig"]["mode"], "AUTO");

        // strict 不外泄进 functionDeclarations
        let (g, _) = convert_to_gemini(&strict_base(json!({"type": "auto"})), "m");
        assert!(
            g["tools"][0]["functionDeclarations"][0]
                .get("strict")
                .is_none()
        );
    }

    /// 对齐 CPA 32842348/ac415c08:Gemini 直连 output_config.format → responseJsonSchema(原样)
    #[test]
    fn test_output_config_json_schema_maps_to_gemini_response_json_schema() {
        let schema = json!({
            "type": "object",
            "properties": {"city": {"type": "string"}},
            "required": ["city"],
            "additionalProperties": false
        });
        let body = json!({
            "model": "m", "max_tokens": 256,
            "output_config": {"effort": "high", "format": {"type": " JSON_Schema ", "schema": schema}},
            "messages": [{"role": "user", "content": "Return Tokyo."}]
        });
        let (gemini, _) = convert_to_gemini(&body, "gemini-2.5-pro");
        let gc = &gemini["generationConfig"];
        assert_eq!(gc["responseMimeType"], "application/json");
        assert_eq!(gc["responseJsonSchema"], schema);
        assert!(gc.get("responseSchema").is_none());
    }

    #[test]
    fn test_output_config_without_valid_json_schema_is_ignored() {
        for format in [
            json!({"type": "json_schema"}),
            json!({"type": "json_schema", "schema": "x"}),
            json!({"type": "text", "schema": {"type": "object"}}),
            json!("json_schema"),
        ] {
            let body = json!({
                "model": "m", "max_tokens": 16,
                "output_config": {"format": format},
                "messages": [{"role": "user", "content": "hi"}]
            });
            let (gemini, _) = convert_to_gemini(&body, "gemini-2.5-pro");
            let gc = &gemini["generationConfig"];
            assert!(gc.get("responseMimeType").is_none(), "{format}");
            assert!(gc.get("responseJsonSchema").is_none(), "{format}");
        }
    }

    #[test]
    fn test_convert_tool_definitions_uses_parameters_json_schema() {
        let tools = vec![json!({
            "name": "Read",
            "description": "Read a file",
            "cache_control": {"type": "ephemeral"},
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {"path": {"type": "STRING"}}
            }
        })];
        let (gemini_tools, short_map) =
            convert_tool_definitions(&tools, SchemaFlavor::Gemini, false, false);

        assert_eq!(gemini_tools.len(), 1);
        assert_eq!(gemini_tools[0]["name"], "Read");
        // 对齐 CPA:parametersJsonSchema 承载,深度清洗后不转小写 type
        let schema = &gemini_tools[0]["parametersJsonSchema"];
        // 对齐 CPA b532db9c:Gemini 直连保留 additionalProperties,不再加提示
        assert_eq!(schema["additionalProperties"], json!(false));
        assert!(schema.get("description").is_none());
        assert_eq!(schema["properties"]["path"]["type"], "STRING");
        assert!(gemini_tools[0].get("input_schema").is_none());
        assert!(gemini_tools[0].get("cache_control").is_none());
        assert_eq!(short_map.get("Read").unwrap(), "Read");
    }

    #[test]
    fn test_terminal_tool_strips_description_parameter() {
        // 对齐 CPA f051442:Terminal 工具剥离 description 参数,防 Gemini 误填自然语言
        let tools = vec![json!({
            "name": "bash",
            "description": "Run shell command",
            "input_schema": {
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "CLI command"},
                    "description": {"type": "string", "description": "Human label"}
                },
                "required": ["command", "description"]
            }
        })];
        let (gemini_tools, _) =
            convert_tool_definitions(&tools, SchemaFlavor::Gemini, false, false);

        let schema = &gemini_tools[0]["parametersJsonSchema"];
        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("command"), "command 必须保留");
        assert!(!props.contains_key("description"), "description 必须剥离");

        let required = schema["required"].as_array().unwrap();
        assert!(
            required.iter().any(|v| v == "command"),
            "command 必须在 required"
        );
        assert!(
            !required.iter().any(|v| v == "description"),
            "description 必须从 required 移除"
        );
    }

    #[test]
    fn test_non_terminal_tool_preserves_description_parameter() {
        // 非 Terminal 工具保留 description 参数
        let tools = vec![json!({
            "name": "search_files",
            "description": "Search files",
            "input_schema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "description": {"type": "string"}
                },
                "required": ["query", "description"]
            }
        })];
        let (gemini_tools, _) =
            convert_tool_definitions(&tools, SchemaFlavor::Gemini, false, false);

        let schema = &gemini_tools[0]["parametersJsonSchema"];
        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("query"));
        assert!(
            props.contains_key("description"),
            "非 Terminal 工具保留 description"
        );

        let required = schema["required"].as_array().unwrap();
        assert!(required.iter().any(|v| v == "query"));
        assert!(required.iter().any(|v| v == "description"));
    }

    #[test]
    fn test_antigravity_requires_validated_placeholder_gate() {
        assert!(antigravity_requires_validated_placeholder("claude-opus-5"));
        assert!(antigravity_requires_validated_placeholder("gemini-3-pro"));
        assert!(antigravity_requires_validated_placeholder(
            "gemini-3.1-pro-preview"
        ));
        assert!(!antigravity_requires_validated_placeholder(
            "gemini-3.8-flash-high"
        ));
        assert!(!antigravity_requires_validated_placeholder(
            "gemini-2.5-pro"
        ));
    }

    #[test]
    fn test_convert_tool_definitions_claude_flattens_multibranch() {
        // 对齐 CPA 5efe9758:仅 AG+claude 展平 parameters 多分支 union
        let tools = vec![json!({
            "name": "submit",
            "description": "d",
            "input_schema": {
                "type": "object",
                "properties": {
                    "item": {
                        "anyOf": [
                            {"type": "string"},
                            {
                                "type": "object",
                                "properties": {"image": {"type": "string"}},
                                "required": ["image"]
                            }
                        ]
                    }
                },
                "required": ["item"]
            }
        })];
        let (claude_tools, _) =
            convert_tool_definitions(&tools, SchemaFlavor::Antigravity, true, true);
        let schema = &claude_tools[0]["parametersJsonSchema"];
        assert!(
            schema["properties"]["item"].get("anyOf").is_none(),
            "{schema}"
        );
        assert_eq!(schema["properties"]["item"]["type"], "object");

        let (ag_tools, _) =
            convert_tool_definitions(&tools, SchemaFlavor::Antigravity, false, false);
        assert_eq!(
            ag_tools[0]["parametersJsonSchema"]["properties"]["item"]["anyOf"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn test_convert_tool_definitions_sanitize_conflict() {
        let tools = vec![
            json!({"name": "tool-name", "input_schema": {"type": "object"}}),
            json!({"name": "tool_name", "input_schema": {"type": "object"}}),
        ];
        let (gemini_tools, short_map) =
            convert_tool_definitions(&tools, SchemaFlavor::Gemini, false, false);
        // 对齐 CPA:"-" 保留,不再冲突
        assert_eq!(gemini_tools[0]["name"], "tool-name");
        assert_eq!(gemini_tools[1]["name"], "tool_name");
        assert_eq!(short_map.get("tool-name").unwrap(), "tool-name");
        assert_eq!(short_map.get("tool_name").unwrap(), "tool_name");
    }

    /// 边界顺序：AG 对齐 CPA（剥 → 首 → 尾），Gemini 直连保持既有（首 → 剥 → 尾）。
    /// 只有「除合成首 user 外全是尾部纯 thought model 回合」时两者结果不同。
    #[test]
    fn boundary_order_antigravity_matches_cpa_gemini_unchanged() {
        let thought_only = json!({"role": "model", "parts": [{"text": "t", "thought": true}]});
        let empty_user = json!({"role": "user", "parts": [{"text": ""}]});

        let mut ag = vec![thought_only.clone()];
        ensure_antigravity_gemini_boundary_user_content(&mut ag);
        assert_eq!(
            ag,
            vec![empty_user.clone(), thought_only.clone(), empty_user.clone()]
        );

        let mut gemini = vec![thought_only.clone()];
        ensure_gemini_boundary_user_content(&mut gemini);
        assert_eq!(gemini, vec![empty_user.clone()]);

        // 常见形态两者一致：尾部纯 thought 被剥，以 user 结尾
        let common = vec![
            json!({"role": "user", "parts": [{"text": "q"}]}),
            json!({"role": "model", "parts": [{"text": "a"}]}),
            thought_only,
        ];
        let (mut a, mut g) = (common.clone(), common);
        ensure_antigravity_gemini_boundary_user_content(&mut a);
        ensure_gemini_boundary_user_content(&mut g);
        assert_eq!(a, g);
        assert_eq!(a.len(), 3);
        assert_eq!(a[2], empty_user);
    }

    /// 对齐 CPA gemini_executor.go Execute/ExecuteStream：Gemini 直连外发前跑
    /// SanitizeGeminiRequestThoughtSignatures——并行 call 只有首个带哨兵，兄弟 call 去签名；
    /// Antigravity 走 prepare 链，不在 converter 里 sanitize。
    #[test]
    fn gemini_direct_sanitizes_parallel_call_signatures() {
        let body = json!({
            "model": "gemini-2.5-pro",
            "max_tokens": 64,
            "messages": [
                {"role": "user", "content": "read both"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "Read", "input": {"p": "/a"}},
                    {"type": "tool_use", "id": "t2", "name": "Read", "input": {"p": "/b"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "a"},
                    {"type": "tool_result", "tool_use_id": "t2", "content": "b"}
                ]}
            ]
        });
        let (gemini, _) = convert_to_gemini(&body, "gemini-2.5-pro");
        let model = gemini["contents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["role"] == "model")
            .expect("model turn");
        let parts = model["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0]["thoughtSignature"],
            crate::convert::signature::GEMINI_SKIP_THOUGHT_SIGNATURE_VALIDATOR
        );
        assert!(parts[1].get("thoughtSignature").is_none());
        assert!(parts[1].get("thought_signature").is_none());

        let (ag, _) =
            convert_to_gemini_with_registry(&body, "gemini-3-pro", SchemaFlavor::Antigravity, &[]);
        let ag_model = ag["contents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["role"] == "model")
            .unwrap();
        assert!(ag_model["parts"][1].get("thoughtSignature").is_some());
    }
}
