use super::reasoning::gpt_compatible_signature;
use super::schema::simplify_pure_const_unions;
use super::*;
use base64::Engine;
use serde_json::json;

fn astra_registry() -> Vec<crate::thinking::ModelCapability> {
    vec![crate::thinking::ModelCapability {
        id: "gpt-6-astra".into(),
        reasoning_levels: vec!["low".into(), "medium".into()],
        force_effort: None,
    }]
}

fn glm51_registry() -> Vec<crate::thinking::ModelCapability> {
    vec![crate::thinking::ModelCapability {
        id: "glm-5.1".into(),
        reasoning_levels: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
        force_effort: None,
    }]
}

#[test]
fn test_system_goes_to_instructions() {
    // 新行为：system → instructions 字段，而非 developer message
    let mut body = json!({
        "model": "test",
        "system": "You are helpful",
        "messages": [{"role": "user", "content": "hi"}]
    });
    let rev = convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["instructions"], "You are helpful");
    assert_eq!(body["input"][0]["role"], "user");
    assert_eq!(body["input"][0]["content"][0]["text"], "hi");
    assert!(rev.is_empty(), "无工具时反向映射为空");
}

#[test]
fn test_gpt_system_goes_to_developer_message() {
    // GPT 上游将 adapter + system 作为 developer 输入，省略空 instructions
    let mut body = json!({
        "model": "test",
        "system": "You are helpful",
        "messages": []
    });
    convert_to_openai_responses(&mut body, "gpt-5.6-terra").unwrap();
    assert!(body.get("instructions").is_none(), "空 instructions 应省略");
    assert_eq!(body["input"][0]["type"], "message");
    assert_eq!(body["input"][0]["role"], "developer");
    let dev_text = body["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(dev_text.starts_with("You are running as a coding agent inside Claude Code CLI"));
    assert!(dev_text.contains("## Destructive actions"));
    assert!(dev_text.contains("Do not infer authorization beyond the current request"));
    assert!(dev_text.contains("You are helpful"));
}

#[test]
fn test_gpt_without_system_no_developer_message() {
    // GPT 上游空 system 时仍注入 adapter block
    let mut body = json!({
        "model": "test",
        "messages": [{"role": "user", "content": "hi"}]
    });
    convert_to_openai_responses(&mut body, "gpt-5.6-sol").unwrap();
    assert!(body.get("instructions").is_none(), "空 instructions 应省略");
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 2); // developer + user
    assert_eq!(input[0]["role"], "developer");
    assert_eq!(input[1]["role"], "user");
    assert_eq!(input[1]["content"][0]["text"], "hi");
}

#[test]
fn test_grok_system_and_adapter_go_to_developer_message() {
    // Grok 线将 adapter + 清洗后的 system 作为 developer 输入，省略空 instructions。
    let mut body = json!({
        "model": "test",
        "system": "You are helpful",
        "messages": []
    });
    convert_to_openai_responses(&mut body, "grok-4.6").unwrap();
    assert!(body.get("instructions").is_none(), "空 instructions 应省略");
    assert_eq!(body["input"][0]["type"], "message");
    assert_eq!(body["input"][0]["role"], "developer");
    let dev_text = body["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(dev_text.starts_with("You are operating inside Claude Code"));
    assert!(dev_text.contains("You are helpful"));
}

#[test]
fn test_grok_adapter_creates_developer_message_without_system() {
    let mut body = json!({
        "model": "test",
        "messages": [{"role": "user", "content": "hi"}]
    });
    convert_to_openai_responses(&mut body, "grok-3").unwrap();
    assert!(body.get("instructions").is_none(), "空 instructions 应省略");
    let input = body["input"].as_array().unwrap();
    assert_eq!(input[0]["role"], "developer");
    assert_eq!(input[0]["content"][0]["text"], GROK_ADAPTER_BLOCK);
    assert_eq!(input[1]["role"], "user");
    assert_eq!(input[1]["content"][0]["text"], "hi");
}

#[test]
fn test_grok_adapter_block_contains_key_constraints() {
    // 验证 GROK_ADAPTER_BLOCK 包含官方 prompt.md 的核心约束
    assert!(GROK_ADAPTER_BLOCK.contains("inside Claude Code's agent loop"));
    assert!(GROK_ADAPTER_BLOCK.contains("Your capabilities are exactly the tools declared"));
    assert!(GROK_ADAPTER_BLOCK.contains("only when tool output supports the claim"));
    assert!(GROK_ADAPTER_BLOCK.contains("Use specialized tools instead of bash commands"));
    assert!(GROK_ADAPTER_BLOCK.contains("Communicate directly and concisely"));
    assert!(GROK_ADAPTER_BLOCK.contains("in complete sentences"));
    assert!(GROK_ADAPTER_BLOCK.contains("NEVER coin acronyms"));
    assert!(GROK_ADAPTER_BLOCK.contains("Always respond in Simplified Chinese"));
}

#[test]
fn test_gpt_codex_adapter_block_contains_key_constraints() {
    assert!(
        GPT_CODEX_ADAPTER_BLOCK
            .starts_with("You are running as a coding agent inside Claude Code CLI")
    );
    assert!(GPT_CODEX_ADAPTER_BLOCK.contains("tools declared in this request"));
    assert!(GPT_CODEX_ADAPTER_BLOCK.contains("Always respond in Simplified Chinese"));
    assert!(GPT_CODEX_ADAPTER_BLOCK.contains("Read / Edit / Write"));
    assert!(GPT_CODEX_ADAPTER_BLOCK.contains("NEVER use Bash (including echo)"));
    assert!(GPT_CODEX_ADAPTER_BLOCK.contains("## Work policy"));
    assert!(GPT_CODEX_ADAPTER_BLOCK.contains("## Destructive actions"));
    assert!(!GPT_CODEX_ADAPTER_BLOCK.contains("Codex"));
    assert!(!GPT_CODEX_ADAPTER_BLOCK.contains("GPT-5"));
    assert!(GPT_CODEX_ADAPTER_BLOCK.contains("git reset --hard"));
    assert!(
        GPT_CODEX_ADAPTER_BLOCK.contains("Do not infer authorization beyond the current request")
    );
    assert!(!GPT_CODEX_ADAPTER_BLOCK.contains("bias towards action"));
    assert!(!GPT_CODEX_ADAPTER_BLOCK.contains("keep working until their intended goal"));
}

#[test]
fn test_gpt6_astra_adapter_block_contains_key_constraints() {
    assert!(
        GPT_6_ASTRA_ADAPTER_BLOCK
            .starts_with("You are running as a coding agent inside Claude Code CLI")
    );
    assert!(GPT_6_ASTRA_ADAPTER_BLOCK.contains("Share one workspace with the user"));
    assert!(GPT_6_ASTRA_ADAPTER_BLOCK.contains("keep working until their intended goal"));
    assert!(!GPT_6_ASTRA_ADAPTER_BLOCK.contains("Codex"));
    assert!(!GPT_6_ASTRA_ADAPTER_BLOCK.contains("GPT-5"));
    assert!(!GPT_6_ASTRA_ADAPTER_BLOCK.contains("based on GPT-6"));
    assert!(GPT_6_ASTRA_ADAPTER_BLOCK.contains("acknowledge capability"));
    assert!(GPT_6_ASTRA_ADAPTER_BLOCK.contains("Compaction does not end the task"));
    assert!(GPT_6_ASTRA_ADAPTER_BLOCK.contains("X, not Y"));
    assert!(GPT_6_ASTRA_ADAPTER_BLOCK.contains("skip mirror tests"));
    assert!(GPT_6_ASTRA_ADAPTER_BLOCK.contains("Read / Edit / Write"));
    assert!(!GPT_6_ASTRA_ADAPTER_BLOCK.contains("## Destructive actions"));
}

#[test]
fn test_gpt_match_case_insensitive() {
    // 判定包含 gpt/openai/codex 或 o1/o3/o4 前缀
    assert!(is_gpt_upstream("GPT-5.6-terra"));
    assert!(is_gpt_upstream("gpt-5.6-terra"));
    assert!(is_gpt_upstream("openai/gpt-5.6"));
    assert!(is_gpt_upstream("codex-mini"));
    assert!(is_gpt_upstream("o3-mini"));
    assert!(is_gpt_upstream("o1-preview"));
    assert!(is_gpt_upstream("o4-high"));
    assert!(!is_gpt_upstream("claude-opus-5"));
    assert!(!is_gpt_upstream("grok-4.6"));
    assert!(!is_gpt_upstream("gemini-2.5-pro"));
}

#[test]
fn test_gpt6_astra_match() {
    assert!(is_gpt6_astra("gpt-6-astra"));
    assert!(is_gpt6_astra("gpt-6"));
    assert!(is_gpt6_astra("openai/gpt-6-astra"));
    assert!(is_gpt6_astra("OPENAI/GPT-6_ASTRA"));
    assert!(is_gpt6_astra("gpt-6-astra-2026-09-01"));
    assert!(!is_gpt6_astra("gpt-5.6-terra"));
    assert!(!is_gpt6_astra("gpt-6-flash"));
    assert!(!is_gpt6_astra("gpt-60"));
    assert!(!is_gpt6_astra("grok-4.6"));
}

#[test]
fn test_system_attribution_and_claude_identity_stripped() {
    let mut body = json!({
        "model": "test",
        "system": [
            {"type": "text", "text": "x-anthropic-billing-header: fp=abc"},
            {"type": "text", "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."},
            {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
            {"type": "text", "text": "Real"}
        ],
        "messages": []
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    // attribution 与 Claude 身份句被过滤，只保留 "Real"
    assert_eq!(body["instructions"], "Real");
}

#[test]
fn test_system_attribution_line_keeps_rest() {
    // 对齐 sub2api be4a4990:归属行与指令同块只删行(CRLF 行尾),非前导字面量不动
    let mut body = json!({
        "model": "test",
        "system": [
            {"type": "text", "text": "x-anthropic-billing-header: fp=abc\r\nKeep these instructions."},
            {"type": "text", "text": "Explain this metadata: x-anthropic-billing-header: fp=abc"}
        ],
        "messages": []
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(
        body["instructions"],
        "Keep these instructions.\n\nExplain this metadata: x-anthropic-billing-header: fp=abc"
    );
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

    convert_to_openai_responses(&mut body, "claude-opus-5").unwrap();

    assert_eq!(
        body["instructions"],
        "You are Claude Code, Anthropic's official CLI for Claude."
    );
}

#[test]
fn test_system_blocks_trimmed_and_blanks_dropped() {
    // 每个块先 trim,空白块丢弃,再用 \n\n 连接
    let mut body = json!({
        "model": "test",
        "system": [
            {"type": "text", "text": "  Block 1  "},
            {"type": "text", "text": "  \n  "},
            {"type": "text", "text": "\n\nBlock 2\n"},
            {"type": "text", "text": ""},
        ],
        "messages": []
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["instructions"], "Block 1\n\nBlock 2");
    assert_eq!(body["input"], json!([]));
}

#[test]
fn test_tool_name_shortened_with_unique_suffix() {
    // 超长名截断;冲突加 _N(对齐 buildShortNameMap)
    let a = "a".repeat(64) + "X";
    let b = "a".repeat(64) + "Y";
    let mut body = json!({
        "model": "test",
        "messages": [],
        "tools": [
            {"name": a, "description": "d", "input_schema": {"type": "object"}},
            {"name": b, "description": "d", "input_schema": {"type": "object"}},
            {"name": "short_tool", "description": "d", "input_schema": {"type": "object"}}
        ]
    });
    let rev = convert_to_openai_responses(&mut body, "test-model").unwrap();
    let sa = body["tools"][0]["name"].as_str().unwrap();
    let sb = body["tools"][1]["name"].as_str().unwrap();
    assert_eq!(sa.len(), 64);
    assert_eq!(sb.len(), 64);
    assert_eq!(body["tools"][2]["name"], "short_tool");
    // 反向映射还原原名
    assert_eq!(rev[sa], a);
    assert_eq!(rev[sb], b);
}

#[test]
fn test_tool_use_name_uses_short_name() {
    let long = "mcp__".to_string() + &"x".repeat(80);
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": long, "input": {}}
            ]}
        ],
        "tools": [{"name": long, "input_schema": {"type": "object"}}]
    });
    let rev = convert_to_openai_responses(&mut body, "test-model").unwrap();
    let short = body["tools"][0]["name"].as_str().unwrap();
    assert_eq!(body["input"][0]["type"], "function_call");
    assert_eq!(body["input"][0]["name"], short);
    assert_eq!(rev[short], long);
}

#[test]
fn test_tool_schema_normalized() {
    // 空 schema → 默认 object;type 缺失补 object;object 无 properties 补 {};strict=false
    let mut body = json!({
        "model": "test",
        "messages": [],
        "tools": [
            {"name": "a", "input_schema": null},
            {"name": "b", "input_schema": {"properties": {"x": {"type": "string"}}}},
            {"name": "c", "input_schema": {"type": "object", "properties": {}}}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(
        body["tools"][0]["parameters"],
        json!({"type": "object", "properties": {}})
    );
    assert_eq!(body["tools"][1]["parameters"]["type"], "object");
    assert_eq!(body["tools"][1]["strict"], false);
    assert!(
        body["tools"][1].get("input_schema").is_none(),
        "input_schema 应剥除"
    );
    assert_eq!(body["tools"][2]["strict"], false);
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
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    let schema = &body["tools"][0]["parameters"];
    assert!(schema.get("required").is_none());
    assert!(schema["properties"]["nested"].get("required").is_none());
    assert_eq!(
        schema["properties"]["sample"]["default"]["required"],
        json!(null)
    );
}

#[test]
fn test_tool_schema_union_non_object_simplified() {
    // xAI 拒收非 object-only 的 root union:整体简化为安全 schema(对齐 CPA)
    let mut body = json!({
        "model": "test",
        "messages": [],
        "tools": [
            {"name": "u", "input_schema": {
                "type": "object",
                "properties": {"v": {"type": "string"}},
                "anyOf": [
                    {"type": "string"},
                    {"type": "object", "properties": {"a": {"type": "string"}}}
                ]
            }}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(
        body["tools"][0]["parameters"],
        json!({"type": "object", "properties": {}, "additionalProperties": true})
    );
}

#[test]
fn test_tool_schema_union_missing_type_filled() {
    // object-only union 分支缺 type → 补 "object",保留原 schema 语义(对齐 CPA)
    let mut body = json!({
        "model": "test",
        "messages": [],
        "tools": [
            {"name": "u", "input_schema": {
                "type": "object",
                "properties": {"v": {"type": "string"}},
                "oneOf": [
                    {"properties": {"a": {"type": "string"}}},
                    {"type": "object", "properties": {"b": {"type": "integer"}}}
                ]
            }}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["tools"][0]["parameters"]["oneOf"][0]["type"], "object");
    assert_eq!(
        body["tools"][0]["parameters"]["properties"]["v"]["type"],
        "string"
    );
}

#[test]
fn test_tool_schema_local_refs_inlined() {
    // 本地 $ref 内联,内联后删除 $defs(对齐 CPA normalizeXAITool InlineLocalRefs)
    let mut body = json!({
        "model": "test",
        "messages": [],
        "tools": [
            {"name": "r", "input_schema": {
                "type": "object",
                "properties": {"user": {"$ref": "#/$defs/User"}},
                "$defs": {"User": {
                    "type": "object",
                    "properties": {"name": {"type": "string"}}
                }}
            }}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    let params = &body["tools"][0]["parameters"];
    assert!(params.get("$defs").is_none());
    assert_eq!(params["properties"]["user"]["type"], "object");
    assert_eq!(
        params["properties"]["user"]["properties"]["name"]["type"],
        "string"
    );
}

#[test]
fn normalize_tool_parameters_literal_ref_keeps_defs() {
    // 字面量 $ref(属性名叫 $ref / default 实例数据里的 $ref):contains_ref 为 true
    // 但无可内联引用,展开结果与原 schema 相同,$defs 未被内联,不得删除
    for schema in [
        json!({
            "type": "object",
            "properties": {"$ref": {"type": "string"}},
            "$defs": {"Foo": {"type": "integer"}}
        }),
        json!({
            "type": "object",
            "properties": {
                "a": {"type": "object", "default": {"$ref": "#/$defs/Person"}}
            },
            "$defs": {"Person": {"type": "object"}}
        }),
    ] {
        let out = normalize_tool_parameters(&schema);
        assert!(
            out.get("$defs").is_some(),
            "字面量 $ref 不应触发 $defs 删除: {out}"
        );
    }
}

#[test]
fn test_tool_schema_union_unresolved_ref_simplified() {
    // 无法内联的 $ref 分支不补 type,非 object-only → 整体简化(对齐 CPA)
    let mut body = json!({
        "model": "test",
        "messages": [],
        "tools": [
            {"name": "r", "input_schema": {
                "type": "object",
                "oneOf": [
                    {"$ref": "#/$defs/Missing"},
                    {"type": "object", "properties": {"a": {"type": "string"}}}
                ]
            }}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(
        body["tools"][0]["parameters"],
        json!({"type": "object", "properties": {}, "additionalProperties": true})
    );
}

#[test]
fn test_custom_tool_round_trip() {
    // custom 工具声明保留 type;tool_use → custom_tool_call(input 解包);
    // tool_result → custom_tool_call_output
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "apply_patch",
                 "input": {"input": "patch-content"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "ok"}
            ]}
        ],
        "tools": [
            {"type": "custom", "name": "apply_patch", "description": "d"}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    // 声明保持 custom,不套 input_schema
    assert_eq!(body["tools"][0]["type"], "custom");
    assert!(body["tools"][0].get("input_schema").is_none());
    // tool_use → custom_tool_call,字符串 input 解包
    assert_eq!(body["input"][0]["type"], "custom_tool_call");
    assert_eq!(body["input"][0]["name"], "apply_patch");
    assert_eq!(body["input"][0]["input"], "patch-content");
    // tool_result → custom_tool_call_output
    assert_eq!(body["input"][1]["type"], "custom_tool_call_output");
    assert_eq!(body["input"][1]["output"], "ok");
}

#[test]
fn test_custom_tool_choice_mapping() {
    let mut body = json!({
        "model": "test",
        "messages": [],
        "tool_choice": {"type": "tool", "name": "apply_patch"},
        "tools": [{"type": "custom", "name": "apply_patch", "description": "d"}]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["tool_choice"]["type"], "custom");
    assert_eq!(body["tool_choice"]["name"], "apply_patch");
}

#[test]
fn test_regular_tool_unaffected_by_custom() {
    // 非 custom 工具仍走 function_call 路径
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "get_weather", "input": {"city": "bj"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "sunny"}
            ]}
        ],
        "tools": [{"name": "get_weather", "input_schema": {"type": "object"}}]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["input"][0]["type"], "function_call");
    assert_eq!(body["input"][1]["type"], "function_call_output");
}

#[test]
fn test_tool_use_empty_string_input_becomes_empty_object_arguments() {
    let mut body = json!({
        "model": "test",
        "messages": [{
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "t1",
                "name": "get_weather",
                "input": ""
            }]
        }]
    });
    convert_to_openai_responses(&mut body, "gpt-5.6").unwrap();
    let call = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(call["arguments"], "{}");
}

#[test]
fn test_tool_use_whitespace_input_becomes_empty_object_arguments() {
    let mut body = json!({
        "model": "test",
        "messages": [{
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "t1",
                "name": "get_weather",
                "input": " \t\n"
            }]
        }]
    });
    convert_to_openai_responses(&mut body, "gpt-5.6").unwrap();
    let call = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(call["arguments"], "{}");
}

#[test]
fn test_tool_use_missing_input_becomes_empty_object_arguments() {
    let mut body = json!({
        "model": "test",
        "messages": [{
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "t1",
                "name": "get_weather"
            }]
        }]
    });
    convert_to_openai_responses(&mut body, "gpt-5.6").unwrap();
    let call = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(call["arguments"], "{}");
}

#[test]
fn test_tool_use_and_result() {
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "get_weather", "input": {"city": "beijing"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "sunny"}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["input"][0]["type"], "function_call");
    assert_eq!(body["input"][0]["call_id"], "t1");
    assert_eq!(body["input"][0]["name"], "get_weather");
    assert_eq!(body["input"][1]["type"], "function_call_output");
    assert_eq!(body["input"][1]["output"], "sunny");
}

#[test]
fn test_orphan_tool_result_becomes_user_text() {
    // 对齐 CPA 8c984672:无配对 tool_use 的 tool_result 不发孤儿
    // function_call_output,转 user text(防上游严格配对校验 400)
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "gone", "content": "leftover output"}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["input"][0]["type"], "message");
    assert_eq!(body["input"][0]["role"], "user");
    assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
    assert_eq!(body["input"][0]["content"][0]["text"], "leftover output");
}

#[test]
fn test_unmatched_explicit_call_id_not_rebound() {
    // 对齐 CPA 8c984672:显式 call_id 与 pending call 不匹配时,
    // 不得被改写/重绑,整体按 user text 发出
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "Read", "input": {}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t_other", "content": "other_result"}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    let items = body["input"].as_array().unwrap();
    assert_eq!(items[0]["type"], "function_call");
    assert_eq!(items[0]["call_id"], "t1");
    for item in items {
        assert_ne!(item["type"], "function_call_output", "{item}");
        if item["type"] == "message" {
            assert_eq!(item["content"][0]["text"], "other_result");
        }
    }
}

#[test]
fn test_consecutive_assistant_turns_merged() {
    // 连续 assistant 消息(thinking + text/tool)合并为一条输入序列,
    // 保序:reasoning → message(output_text) → function_call。
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [{"type": "thinking", "thinking": "t1"}]},
            {"role": "assistant", "content": [
                {"type": "text", "text": "answer"},
                {"type": "tool_use", "id": "c1", "name": "Read", "input": {"p": "a"}}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 3);
    assert_eq!(input[0]["type"], "reasoning");
    assert_eq!(input[0]["content"], "t1");
    assert_eq!(input[1]["type"], "message");
    assert_eq!(input[1]["content"][0]["text"], "answer");
    assert_eq!(input[2]["type"], "function_call");
    assert_eq!(input[2]["call_id"], "c1");
}

#[test]
fn test_gpt_unsigned_thinking_is_dropped() {
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "private trace"},
                {"type": "text", "text": "answer"}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "gpt-5.6-terra").unwrap();
    let input = body["input"].as_array().unwrap();
    // developer message + assistant message
    assert_eq!(input.len(), 2);
    assert_eq!(input[0]["role"], "developer"); // adapter block
    assert_eq!(input[1]["type"], "message");
    assert_eq!(input[1]["content"][0]["text"], "answer");
    // 无签名 thinking 被丢弃(无 reasoning 项)
    assert!(!input.iter().any(|i| i["type"] == "reasoning"));
}

#[test]
fn test_thinking_signature_gpt_compat_kept_else_dropped() {
    // 严格 Fernet 校验:gAAAA + 合法密文长度 → reasoning;其余首字节 → 丢弃
    const VALID: &str = "gAAAAAAAAAAAAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSYnKCkqKywtLi8wMTIzNDU2Nzg5Ojs8PT4_QA";
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "t1", "signature": VALID},
                {"type": "thinking", "thinking": "t2", "signature": "C4x2 weird"},
                {"type": "text", "text": "answer"}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "gpt-5.6-terra").unwrap();
    // input[0] = developer (adapter), input[1] = reasoning, input[2] = message
    assert_eq!(body["input"][0]["role"], "developer");
    assert_eq!(body["input"][1]["type"], "reasoning");
    assert_eq!(body["input"][1]["encrypted_content"], VALID);
    assert_eq!(body["input"][1]["summary"], json!([]));
    assert_eq!(body["input"][2]["type"], "message");
    assert_eq!(body["input"][2]["content"][0]["text"], "answer");
}

#[test]
fn test_thinking_grok_model_drops_foreign_envelope() {
    // grok 目标:Claude/GPT/Gemini 信封剥离,opaque 才回放
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "t", "signature": "C4x2 opaque"}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "grok-3").unwrap();
    let input = body["input"].as_array().unwrap();
    // grok 注入 developer message，外来信封被丢弃后只剩 developer
    assert_eq!(input.len(), 1);
    assert_eq!(input[0]["role"], "developer");
}

#[test]
fn test_thinking_grok_model_drops_gpt_envelope() {
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "t", "signature": "gAAAA-from-gpt"}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "grok-3").unwrap();
    let input = body["input"].as_array().unwrap();
    // grok 注入 developer message，GPT 信封被丢弃后只剩 developer
    assert_eq!(input.len(), 1);
    assert_eq!(input[0]["role"], "developer");
}

#[test]
fn test_thinking_grok_model_replays_opaque() {
    // 构造合法的高熵 Grok encrypted_content(standard base64, 无填充, 高熵)
    let mut high_entropy = vec![0u8; 64];
    for (i, byte) in high_entropy.iter_mut().enumerate() {
        *byte = (i * 13 % 256) as u8;
    }
    let valid_grok_sig = base64::engine::general_purpose::STANDARD_NO_PAD.encode(&high_entropy);

    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "t", "signature": valid_grok_sig}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "grok-3").unwrap();
    let input = body["input"].as_array().unwrap();
    // grok 注入 developer message，opaque 签名回放为 reasoning
    assert_eq!(input.len(), 2);
    assert_eq!(input[0]["role"], "developer");
    assert_eq!(input[1]["type"], "reasoning");
    assert_eq!(input[1]["encrypted_content"], valid_grok_sig);
}

#[test]
fn test_grok_replayed_thinking_signature_gets_empty_summary() {
    // 对齐 sub2api aff181087:grok 出站 reasoning 项必须带 summary 数组
    let mut high_entropy = vec![0u8; 64];
    for (i, byte) in high_entropy.iter_mut().enumerate() {
        *byte = (i * 13 % 256) as u8;
    }
    let valid_grok_sig = base64::engine::general_purpose::STANDARD_NO_PAD.encode(&high_entropy);
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "step", "signature": valid_grok_sig},
                {"type": "text", "text": "hello"}
            ]},
            {"role": "user", "content": "again"}
        ]
    });
    convert_to_openai_responses(&mut body, "grok-4.7").unwrap();
    let reasoning = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "reasoning")
        .expect("reasoning item");
    assert_eq!(reasoning["encrypted_content"], valid_grok_sig.as_str());
    // 转换本身不写 summary,由 grok 出站收尾补齐
    assert!(reasoning.get("summary").is_none());

    assert!(ensure_grok_reasoning_summary(&mut body));
    let reasoning = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "reasoning")
        .unwrap();
    assert_eq!(reasoning["summary"], json!([]));
    assert_eq!(reasoning["encrypted_content"], valid_grok_sig.as_str());
    // 幂等:已是数组不再改
    assert!(!ensure_grok_reasoning_summary(&mut body));
}

#[test]
fn test_ensure_grok_reasoning_summary_rules() {
    let mut body = json!({
        "input": [
            {"type": "message", "role": "user", "content": "hi"},
            {"type": "reasoning", "encrypted_content": "enc-missing"},
            {"type": "reasoning", "encrypted_content": "enc-null", "summary": null},
            {"type": "reasoning", "encrypted_content": "enc-bad", "summary": "invalid"},
            {"type": "reasoning", "encrypted_content": "enc-keep", "summary": [{"type": "summary_text", "text": "keep"}]},
            {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"}
        ]
    });
    assert!(ensure_grok_reasoning_summary(&mut body));
    let input = body["input"].as_array().unwrap();
    assert!(input[0].get("summary").is_none());
    assert_eq!(input[1]["summary"], json!([]));
    assert_eq!(input[2]["summary"], json!([]));
    assert_eq!(input[3]["summary"], json!([]));
    assert_eq!(
        input[4]["summary"],
        json!([{"type": "summary_text", "text": "keep"}])
    );
    assert!(input[5].get("summary").is_none());
    assert!(!ensure_grok_reasoning_summary(&mut body));
}

#[test]
fn test_grok_unsigned_thinking_is_dropped() {
    // grok 对齐 GPT:无签名 thinking 丢弃(明文 reasoning 无法缓存会导致死循环)
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "private trace"},
                {"type": "text", "text": "answer"}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "grok-4.6").unwrap();
    let input = body["input"].as_array().unwrap();
    // grok 现在注入 developer message，input[0] 是 developer，input[1] 是 message
    assert_eq!(input.len(), 2);
    assert_eq!(input[0]["role"], "developer");
    assert_eq!(input[1]["type"], "message");
    assert_eq!(input[1]["role"], "assistant");
    assert_eq!(input[1]["content"][0]["text"], "answer");
    // 无签名 thinking 被丢弃(无 reasoning 项)
    assert!(!input.iter().any(|i| i["type"] == "reasoning"));
}

#[test]
fn test_trim_encrypted_reasoning_items() {
    let mut body = json!({
        "store": false,
        "input": [
            {"type": "reasoning", "id": "rs_1", "encrypted_content": "gAAAA-bad", "content": null},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "reasoning", "encrypted_content": "gAAAA-keep-text", "content": "think"}
        ]
    });
    assert!(trim_encrypted_reasoning_items(&mut body));
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 2);
    assert_eq!(input[0]["type"], "message");
    assert_eq!(input[1]["type"], "reasoning");
    assert_eq!(input[1]["content"], "think");
    assert!(input[1].get("encrypted_content").is_none());
    assert!(!trim_encrypted_reasoning_items(&mut body));
}

#[test]
fn test_sanitize_gpt_reasoning_items() {
    const VALID: &str = "gAAAAAAAAAAAAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSYnKCkqKywtLi8wMTIzNDU2Nzg5Ojs8PT4_QA";
    let mut body = json!({
        "store": false,
        "input": [
            {"type": "reasoning", "id": "rs_bad", "encrypted_content": "gAAAA-replay", "content": null, "summary": []},
            {"type": "reasoning", "id": "rs_text", "encrypted_content": " ", "content": "keep"},
            {"type": "reasoning", "id": "rs_summary", "encrypted_content": null, "summary": ["keep"]},
            {"type": "reasoning", "id": "rs_valid", "encrypted_content": VALID, "content": null, "summary": []},
            {"type": "reasoning", "id": "rs_orphan", "content": null, "summary": []},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
        ]
    });

    assert!(sanitize_gpt_reasoning_items(&mut body));
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 4);
    assert_eq!(input[0]["content"], "keep");
    assert!(input[0].get("encrypted_content").is_none());
    assert!(input[0].get("id").is_none());
    assert_eq!(input[1]["summary"], json!(["keep"]));
    assert!(input[1].get("encrypted_content").is_none());
    assert!(input[1].get("id").is_none());
    assert_eq!(input[2]["encrypted_content"], VALID);
    assert_eq!(input[2]["id"], "rs_valid");
    assert_eq!(input[3]["type"], "message");
    assert!(!sanitize_gpt_reasoning_items(&mut body));
}

#[test]
fn test_sanitize_gpt_reasoning_promotes_content_to_summary() {
    // 对齐 CPA:reasoning.content 数组(官方 Codex schema maxItems:0)清空;
    // summary 为空时 reasoning_text 先提升为 summary_text
    let mut body = json!({
        "store": false,
        "input": [
            {"type": "reasoning", "id": "rs_a", "content": [
                {"type": "reasoning_text", "text": "明文思考"}
            ]},
            {"type": "reasoning", "content": [
                {"type": "reasoning_text", "text": "保留"}
            ], "summary": [{"type": "summary_text", "text": "已有"}]},
            {"type": "reasoning", "content": [
                {"type": "input_text", "text": "非 reasoning_text 不提升"}
            ]}
        ]
    });
    assert!(sanitize_gpt_reasoning_items(&mut body));
    let input = body["input"].as_array().unwrap();
    // item0:content 提升进 summary 后强制清空
    assert_eq!(
        input[0]["summary"],
        json!([{"type": "summary_text", "text": "明文思考"}])
    );
    assert_eq!(input[0]["content"], json!([]));
    // item1:summary 非空,不提升,仅清空 content
    assert_eq!(
        input[1]["summary"],
        json!([{"type": "summary_text", "text": "已有"}])
    );
    assert_eq!(input[1]["content"], json!([]));
    // item2:无 reasoning_text,summary 不动,content 仍清空
    assert!(input[2].get("summary").is_none());
    assert_eq!(input[2]["content"], json!([]));
}

#[test]
fn test_sanitize_gpt_reasoning_keeps_id_with_store_true() {
    let mut body = json!({
        "store": true,
        "input": [{
            "type": "reasoning",
            "id": "rs_stored",
            "encrypted_content": null,
            "content": "keep"
        }]
    });

    assert!(sanitize_gpt_reasoning_items(&mut body));
    assert_eq!(body["input"][0]["id"], "rs_stored");
    assert!(body["input"][0].get("encrypted_content").is_none());
    assert_eq!(body["input"][0]["content"], "keep");
}

#[test]
fn test_is_thinking_signature_invalid() {
    assert!(is_thinking_signature_invalid(
        br#"{"error":{"code":"invalid_encrypted_content","message":"bad"}}"#
    ));
    assert!(is_thinking_signature_invalid(
        br#"{"error":{"message":"Invalid signature in thinking block"}}"#
    ));
    assert!(is_thinking_signature_invalid(
        br#"{"error":{"message":"Could not decrypt"}}"#
    ));
    assert!(!is_thinking_signature_invalid(
        br#"{"error":{"message":"context_length_exceeded"}}"#
    ));
}

#[test]
fn test_redacted_thinking_ignored_across_models_and_roles() {
    for (model, role, data) in [
        ("grok-3", "assistant", "opaque_payload_xyz"),
        ("gpt-5", "assistant", "opaque_payload_xyz"),
        ("gpt-5", "user", "should_ignore"),
    ] {
        let mut body = json!({
            "model": "test",
            "messages": [{"role": role, "content": [
                {"type": "redacted_thinking", "data": data}
            ]}]
        });
        convert_to_openai_responses(&mut body, model).unwrap();
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 1, "{model}: {role}");
        assert_eq!(input[0]["role"], "developer", "{model}: {role}");
    }
}

#[test]
fn test_reasoning_effort_defaults_and_explicit_values() {
    for (model, mut body, expected) in [
        (
            "test-model",
            json!({"model": "test", "messages": []}),
            "medium",
        ),
        (
            "gpt-5.4",
            json!({"model": "test", "messages": []}),
            "medium",
        ),
        (
            "test-model",
            json!({"model": "test", "messages": [], "thinking": {"type": "enabled", "budget_tokens": 8192}}),
            "medium",
        ),
        (
            "test-model",
            json!({"model": "test", "messages": [], "thinking": {"type": "adaptive", "output_config": {"effort": "high"}}}),
            "high",
        ),
        (
            "gpt-5.6-terra",
            json!({"model": "test", "messages": [], "output_config": {"effort": "high"}}),
            "high",
        ),
    ] {
        convert_to_openai_responses(&mut body, model).unwrap();
        assert_eq!(body["reasoning"]["effort"], expected, "{model}");
    }
}

#[test]
fn test_gpt6_astra_effort_handling() {
    // 测试 Astra default effort 和 explicit effort
    struct Case {
        name: &'static str,
        body: Value,
        expected_effort: &'static str,
    }

    let cases = vec![
        Case {
            name: "default effort low",
            body: json!({"model": "test", "messages": []}),
            expected_effort: "low",
        },
        Case {
            name: "explicit effort high clamps to medium",
            body: json!({
                "model": "test",
                "output_config": {"effort": "high"},
                "messages": []
            }),
            expected_effort: "medium",
        },
    ];

    for case in cases {
        let mut body = case.body.clone();
        convert_to_openai_responses_with(&mut body, "gpt-6-astra", &astra_registry()).unwrap();
        assert_eq!(
            body["reasoning"]["effort"], case.expected_effort,
            "Failed at case: {}",
            case.name
        );
    }
}

#[test]
fn test_force_effort_overrides_inbound_and_default() {
    // force_effort 固定档:显式 effort 与默认 effort 均改写为固定值
    let registry = vec![crate::thinking::ModelCapability {
        id: "gpt-6-astra".into(),
        reasoning_levels: vec!["low".into(), "medium".into()],
        force_effort: Some("low".into()),
    }];
    let mut explicit = json!({
        "model": "test",
        "output_config": {"effort": "high"},
        "messages": []
    });
    convert_to_openai_responses_with(&mut explicit, "gpt-6-astra", &registry).unwrap();
    assert_eq!(explicit["reasoning"]["effort"], "low");

    let mut no_effort = json!({"model": "test", "messages": []});
    convert_to_openai_responses_with(&mut no_effort, "gpt-6-astra", &registry).unwrap();
    assert_eq!(no_effort["reasoning"]["effort"], "low");
}

#[test]
fn test_output_config_format_maps_to_text_format() {
    // output_config.format(json_schema)→ text.format(对齐 convertClaudeRequestToCodex)
    let mut body = json!({
        "model": "test",
        "output_config": {"format": {
            "type": "json_schema",
            "schema": {
                "type": "object",
                "properties": {"answer": {"type": "string"}},
                "required": ["answer"],
                "additionalProperties": false
            }
        }},
        "messages": []
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["text"]["format"]["type"], "json_schema");
    // name 缺省 → cli_proxy_structured_output;strict 缺省 → true
    assert_eq!(
        body["text"]["format"]["name"],
        "cli_proxy_structured_output"
    );
    assert_eq!(body["text"]["format"]["strict"], true);
    assert_eq!(
        body["text"]["format"]["schema"]["properties"]["answer"]["type"],
        "string"
    );
}

#[test]
fn test_output_config_format_custom_name_and_strict_false() {
    let mut body = json!({
        "model": "test",
        "output_config": {"format": {
            "type": "json_schema",
            "name": "custom_schema",
            "strict": false,
            "schema": {"type": "object"}
        }},
        "messages": []
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["text"]["format"]["name"], "custom_schema");
    assert_eq!(body["text"]["format"]["strict"], false);
}

#[test]
fn test_output_config_format_optional_property_downgrades_strict() {
    let mut body = json!({
        "model": "test",
        "output_config": {"format": {
            "type": "json_schema",
            "name": "cli_proxy_structured_output",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": {
                    "answer": {"type": "string"},
                    "impossible": {"type": "string"}
                },
                "required": ["answer"],
                "additionalProperties": false
            }
        }},
        "messages": []
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["text"]["format"]["strict"], false);
    assert_eq!(
        body["text"]["format"]["name"],
        "cli_proxy_structured_output"
    );
}

#[test]
fn test_output_config_without_format_no_text() {
    // 仅 effort / 缺 format 且非 GPT → 不发 text(对齐 CPA effort-only 子例)
    let mut body = json!({
        "model": "test",
        "thinking": {"type": "adaptive"},
        "output_config": {"effort": "high"},
        "messages": []
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert!(body.get("text").is_none());
    assert_eq!(body["reasoning"]["effort"], "high");
}

#[test]
fn test_gpt_upstream_strips_claude_triggers() {
    // GPT 上游清洗 CC 2.1.354 system:保留 Memory/Environment/Language/Harness,剥离 Claude 身份/产品目录/Output Style/agent 列表
    let mut body = json!({
        "model": "test",
        "system": r#"
You are an interactive agent that helps users according to your "Output Style", which describes how you should respond to user queries.

Available agent types for the Agent tool:
- claude: Catch-all for any task
- Explore: Read-only search agent

# Memory
Memory path: /home/user/.claude/memory

# Environment
Working directory: /project
Shell: bash
- Claude Code is available as a CLI in the terminal, desktop app (Mac/Windows), web app (claude.ai/code), and IDE extensions (VS Code, JetBrains).
- The most recent Claude models are the Claude 5 family. Default to the latest and most capable Claude models.
- Fast mode for Claude Code gives faster output on this session's model if it supports fast mode, and otherwise switches the session to Claude Opus.

# Output Style: Concise
Keep responses short.
## Rules
- Never ramble.

# Concise Style Active
Respond briefly.

# Language
Always respond in Simplified Chinese (简体中文).

# Harness
This iteration of Claude is Claude Fable 5.2, the newest model in Anthropic's Claude 5 family.
- Tools run behind a user-selected permission mode.

IMPORTANT: Assist with authorized security testing, defensive security, CTF challenges.
"#,
        "messages": [{"role": "user", "content": "test"}]
    });
    convert_to_openai_responses(&mut body, "gpt-5.4").unwrap();

    let dev_text = body["input"][0]["content"][0]["text"].as_str().unwrap();

    // adapter 前缀存在
    assert!(dev_text.starts_with("You are running as a coding agent inside Claude Code CLI"));
    assert!(dev_text.contains("## Destructive actions"));

    // 保留的块
    assert!(dev_text.contains("# Memory"));
    assert!(dev_text.contains("Memory path: /home/user/.claude/memory"));
    assert!(dev_text.contains("# Environment"));
    assert!(dev_text.contains("Working directory: /project"));
    assert!(dev_text.contains("# Language"));
    assert!(dev_text.contains("Simplified Chinese"));
    assert!(dev_text.contains("# Harness"));
    assert!(dev_text.contains("Tools run behind a user-selected permission mode."));

    // 剥离的块
    assert!(!dev_text.contains("Output Style"));
    assert!(!dev_text.contains("Available agent types"));
    assert!(!dev_text.contains("- claude: Catch-all"));
    assert!(!dev_text.contains("# Output Style: Concise"));
    assert!(!dev_text.contains("Keep responses short"));
    assert!(!dev_text.contains("## Rules"));
    assert!(!dev_text.contains("Never ramble"));
    assert!(!dev_text.contains("# Concise Style Active"));
    assert!(!dev_text.contains("Respond briefly"));
    assert!(!dev_text.contains("This iteration of Claude is"));
    assert!(!dev_text.contains("The most recent Claude models are"));
    assert!(!dev_text.contains("IMPORTANT: Assist with authorized security testing"));
    assert!(!dev_text.contains("Claude Code is available as a CLI"));
    assert!(!dev_text.contains("Fast mode for Claude Code"));
}

#[test]
fn test_strip_cc21354_parser_edge_cases() {
    // 1. 顶层 # Environment 全为 Anthropic 产品行时,空标题自动裁剪;紧邻 # Harness 保留
    let top_env = strip_claude_system_for_chat(
        r#"You are an interactive agent that helps users according to your "Output Style", which describes how you should respond to user queries.

# Environment
- Claude Code is available as a CLI in the terminal.
- The most recent Claude models are the Claude 5 family.
- Fast mode for Claude Code gives faster output on this session's model.

# Harness
This iteration of Claude is Claude Fable 5.1, a model in Anthropic's Claude 5 family.
Available agent types are listed in <system-reminder> messages in the conversation.
- Prefer dedicated tools.
"#,
    );
    assert!(!top_env.contains("# Environment"));
    assert!(!top_env.contains("Output Style"));
    assert!(!top_env.contains("This iteration of Claude is"));
    assert!(top_env.contains("# Harness"));
    assert!(top_env.contains("Available agent types are listed in <system-reminder>"));
    assert!(top_env.contains("- Prefer dedicated tools."));

    // 2. Available agent types 无 # MCP Server Instructions 时不吞掉后续 skills / hooks / 日期,且不丢弃前置保留段落
    let no_mcp = strip_claude_system_for_chat(
        r#"Intro line to keep.

Available agent types for the Agent tool:
- general-purpose: General agent
  with indented continuation line
- Explore: Read-only agent

The following skills are available for use with the Skill tool:
- commit: Create a git commit

Hooks configured for this session.

Today's date is 2026-12-22.

Concise output style is active. Remember to follow the specific guidelines for this style.
"#,
    );
    assert!(no_mcp.contains("Intro line to keep."));
    assert!(!no_mcp.contains("Available agent types for the Agent tool:"));
    assert!(!no_mcp.contains("general-purpose"));
    assert!(!no_mcp.contains("indented continuation"));
    assert!(no_mcp.contains("The following skills are available for use with the Skill tool:"));
    assert!(no_mcp.contains("- commit: Create a git commit"));
    assert!(no_mcp.contains("Hooks configured for this session."));
    assert!(no_mcp.contains("Today's date is 2026-12-22."));
    assert!(!no_mcp.contains("output style is active."));

    // 3. Available agent types 后紧跟 # MCP Server Instructions 同样安全切换
    let with_mcp = strip_claude_system_for_chat(
        r#"Available agent types for the Agent tool:
- Explore: Read-only agent

# MCP Server Instructions
Use server X carefully.
"#,
    );
    assert!(!with_mcp.contains("Available agent types"));
    assert!(with_mcp.contains("# MCP Server Instructions"));
    assert!(with_mcp.contains("Use server X carefully."));

    // 4. 围栏代码块内 # 标题、尖括号示例与黑名单字面量均不切段、不误删
    let fenced = strip_claude_system_for_chat(
        "# Memory
```markdown
# Output Style: fake inside fence
<the fact; details>
This iteration of Claude is example
```
Real memory line.
",
    );
    assert!(fenced.contains("# Memory"));
    assert!(fenced.contains("# Output Style: fake inside fence"));
    assert!(fenced.contains("<the fact; details>"));
    assert!(fenced.contains("This iteration of Claude is example"));
    assert!(fenced.contains("Real memory line."));

    // 5. 丢弃段内 ## / ### 子标题不会提前跳出 Discard,直到同级 # 标题才恢复;无剥离的父标题+子标题保留
    let subheadings = strip_claude_system_for_chat(
        r#"# Output Style: Concise
Top rule.
## Subheading A
Detail A.
### Subheading B
Detail B.
# Parent Section
## Child Section
Keep child body.
"#,
    );
    assert!(!subheadings.contains("# Output Style: Concise"));
    assert!(!subheadings.contains("Subheading A"));
    assert!(!subheadings.contains("Subheading B"));
    assert!(subheadings.contains("# Parent Section"));
    assert!(subheadings.contains("## Child Section"));
    assert!(subheadings.contains("Keep child body."));
}

#[test]
fn test_gpt_strip_preserves_claudemd_and_memory() {
    // 确保 CLAUDE.md 与 memory 内容不被剥离
    let mut body = json!({
        "model": "test",
        "system": r#"
# claudeMd
Contents of /Users/user/.claude/CLAUDE.md:
Project-specific instructions here.

Contents of /Users/user/.claude/memory/MEMORY.md:
- [fact1](fact1.md) — description

# Output Style: Concise
Drop me.
"#,
        "messages": [{"role": "user", "content": "hi"}]
    });
    convert_to_openai_responses(&mut body, "o1-preview").unwrap();

    let dev_text = body["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(dev_text.contains("# claudeMd"));
    assert!(dev_text.contains("Contents of /Users/user/.claude/CLAUDE.md"));
    assert!(dev_text.contains("Project-specific instructions"));
    assert!(dev_text.contains("Contents of /Users/user/.claude/memory"));
    assert!(!dev_text.contains("# Output Style: Concise"));
    assert!(!dev_text.contains("Drop me."));
}

#[test]
fn test_grok_upstream_also_strips_triggers() {
    // Grok 上游同样清洗 system,剥离触发块
    let mut body = json!({
        "model": "test",
        "system": r#"# Output Style: Concise
Be brief.

# Memory
Path: /memory

# Concise Style Active
Short answers only."#,
        "messages": [{"role": "user", "content": "test"}]
    });
    convert_to_openai_responses(&mut body, "grok-3.5").unwrap();

    let dev_text = body["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(dev_text.starts_with("You are operating inside Claude Code"));
    assert!(dev_text.contains("# Memory"));
    assert!(dev_text.contains("Path: /memory"));
    // 触发块被剥离
    assert!(!dev_text.contains("# Output Style: Concise"));
    assert!(!dev_text.contains("# Concise Style Active"));
}

#[test]
fn test_gpt_upstream_injects_adapter_block() {
    // GPT 上游注入 GPT_CODEX_ADAPTER_BLOCK 作为 developer message 前缀
    let mut body = json!({
        "model": "test",
        "system": "Custom system instructions",
        "messages": [{"role": "user", "content": "hello"}]
    });
    convert_to_openai_responses(&mut body, "gpt-5.4").unwrap();

    assert!(body.get("instructions").is_none(), "空 instructions 应省略");
    let input = body["input"].as_array().unwrap();
    assert_eq!(input[0]["role"], "developer");
    let dev_text = input[0]["content"][0]["text"].as_str().unwrap();
    assert!(dev_text.starts_with("You are running as a coding agent inside Claude Code CLI"));
    assert!(!dev_text.contains("Codex"));
    assert!(!dev_text.contains("GPT-5"));
    assert!(dev_text.contains("tools declared in this request"));
    assert!(dev_text.contains("Simplified Chinese"));
    assert!(dev_text.contains("Read / Edit / Write"));
    assert!(dev_text.contains("NEVER use Bash (including echo)"));
    assert!(dev_text.contains("## Destructive actions"));
    assert!(dev_text.contains("git reset --hard"));
    assert!(dev_text.contains("Do not infer authorization beyond the current request"));
    assert!(!dev_text.contains("bias towards action"));
    assert!(!dev_text.contains("easiest 25%"));
    assert!(dev_text.contains("Custom system instructions"));
}

#[test]
fn test_gpt6_astra_injects_adapter_block() {
    let mut body = json!({
        "model": "test",
        "system": "Custom system instructions",
        "messages": [{"role": "user", "content": "hello"}]
    });
    convert_to_openai_responses(&mut body, "gpt-6-astra").unwrap();

    assert!(body.get("instructions").is_none(), "空 instructions 应省略");
    let input = body["input"].as_array().unwrap();
    assert_eq!(input[0]["role"], "developer");
    let dev_text = input[0]["content"][0]["text"].as_str().unwrap();
    assert!(dev_text.starts_with("You are running as a coding agent inside Claude Code CLI"));
    assert!(!dev_text.contains("Codex"));
    assert!(!dev_text.contains("based on GPT-6"));
    assert!(dev_text.contains("Share one workspace with the user"));
    assert!(dev_text.contains("Claude Code CLI"));
    assert!(dev_text.contains("tools declared in this request"));
    assert!(dev_text.contains("Simplified Chinese"));
    assert!(dev_text.contains("Read / Edit / Write"));
    assert!(dev_text.contains("NEVER use Bash (including echo)"));
    assert!(dev_text.contains("persist across turns"));
    assert!(dev_text.contains("acknowledge capability"));
    assert!(dev_text.contains("keep working until their intended goal"));
    assert!(dev_text.contains("Compaction does not end the task"));
    assert!(dev_text.contains("X, not Y"));
    assert!(dev_text.contains("skip mirror tests"));
    assert!(dev_text.contains("Custom system instructions"));
    assert!(!dev_text.contains("functions.exec"));
    assert!(!dev_text.contains("commentary"));
}

#[test]
fn test_gpt6_alias_uses_astra_adapter() {
    let mut body = json!({
        "model": "test",
        "messages": [{"role": "user", "content": "hi"}]
    });
    convert_to_openai_responses(&mut body, "gpt-6").unwrap();
    let dev_text = body["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(dev_text.starts_with("You are running as a coding agent inside Claude Code CLI"));
    assert!(dev_text.contains("Share one workspace with the user"));
    assert!(dev_text.contains("keep working until their intended goal"));
    assert!(!dev_text.contains("Codex"));
}

#[test]
fn test_gpt_upstream_adapter_with_empty_system() {
    // GPT 上游空 system 时只发 adapter block（无多余换行）
    let mut body = json!({
        "model": "test",
        "messages": [{"role": "user", "content": "test"}]
    });
    convert_to_openai_responses(&mut body, "o1-preview").unwrap();

    let input = body["input"].as_array().unwrap();
    assert_eq!(input[0]["role"], "developer");
    let dev_text = input[0]["content"][0]["text"].as_str().unwrap();
    assert!(dev_text.starts_with("You are running as a coding agent inside Claude Code CLI"));
    assert!(dev_text.contains("## Destructive actions"));
    assert!(!dev_text.contains("Codex"));
    // adapter block 本身包含多个 \n\n 分隔的段落，这是正常的
    // 只要不是在末尾追加了额外的 "\n\n" + 空 system 即可
    assert!(!dev_text.ends_with("\n\n"));
}

#[test]
fn test_grok_upstream_still_injects_grok_adapter() {
    // Grok 上游仍然注入 GROK_ADAPTER_BLOCK(无回归)
    let mut body = json!({
        "model": "test",
        "system": "Test system",
        "messages": [{"role": "user", "content": "hi"}]
    });
    convert_to_openai_responses(&mut body, "grok-3.5").unwrap();

    let input = body["input"].as_array().unwrap();
    assert_eq!(input[0]["role"], "developer");
    let dev_text = input[0]["content"][0]["text"].as_str().unwrap();
    assert!(dev_text.starts_with("You are operating inside Claude Code's agent loop"));
    assert!(dev_text.contains("Test system"));
}

#[test]
fn test_non_adapter_upstream_uses_instructions() {
    // 非 adapter 上游(glm/deepseek/claude)将清洗后 system → instructions,不注入 developer 块
    for model in ["glm-5.1", "claude-opus-5"] {
        let mut body = json!({
            "model": "test",
            "system": "System prompt",
            "messages": [{"role": "user", "content": "test"}]
        });
        convert_to_openai_responses(&mut body, model).unwrap();

        assert_eq!(body["instructions"], "System prompt", "{model}");
        let input = body["input"].as_array().unwrap();
        // 首条消息应该是 user,不是 developer
        assert_eq!(input[0]["role"], "user", "{model}");
        assert_eq!(input.len(), 1, "{model}");
    }
}

#[test]
fn test_non_adapter_responses_upstream_strips_claude_triggers() {
    // 所有非 Claude Responses 上游(含非 adapter 的 glm/deepseek)先 strip 再入 instructions
    let system = r#"
Available agent types for the Agent tool:
- claude: Catch-all for any task

# Memory
Memory path: /home/user/.claude/memory

# Environment
Working directory: /project

# Output Style: Concise
Keep responses short.

# Language
Always respond in Simplified Chinese (简体中文).

# Harness
This iteration of Claude is Claude Fable 5, a model in Anthropic's Claude 5 family.
- Prefer dedicated tools.

IMPORTANT: Assist with authorized security testing, defensive security, CTF challenges.

User custom system prompt line.
"#;
    for model in ["glm-5.1", "deepseek-chat", "test-model"] {
        let mut body = json!({
            "model": "test",
            "system": system,
            "messages": [{"role": "user", "content": "test"}]
        });
        convert_to_openai_responses(&mut body, model).unwrap();

        let instructions = body["instructions"].as_str().unwrap();
        assert!(
            body.get("input").unwrap().as_array().unwrap()[0]["role"] == "user",
            "{model}"
        );

        // 白名单保留
        assert!(instructions.contains("# Memory"), "{model}");
        assert!(
            instructions.contains("Memory path: /home/user/.claude/memory"),
            "{model}"
        );
        assert!(instructions.contains("# Environment"), "{model}");
        assert!(
            instructions.contains("Working directory: /project"),
            "{model}"
        );
        assert!(instructions.contains("# Language"), "{model}");
        assert!(instructions.contains("Simplified Chinese"), "{model}");
        assert!(instructions.contains("# Harness"), "{model}");
        assert!(
            instructions.contains("- Prefer dedicated tools."),
            "{model}"
        );
        assert!(
            instructions.contains("User custom system prompt line."),
            "{model}"
        );

        // 触发块剥离(与 GPT 路径同一套 scrub)
        assert!(!instructions.contains("Available agent types"), "{model}");
        assert!(!instructions.contains("# Output Style: Concise"), "{model}");
        assert!(!instructions.contains("Keep responses short"), "{model}");
        assert!(
            !instructions.contains("This iteration of Claude is"),
            "{model}"
        );
        assert!(
            !instructions.contains("IMPORTANT: Assist with authorized security testing"),
            "{model}"
        );
    }
}

#[test]
fn test_gpt_upstream_injects_text_verbosity_low() {
    // GPT 目标且无 format 时自动注入 text.verbosity = "low"
    let mut body = json!({
        "model": "test",
        "messages": []
    });
    convert_to_openai_responses(&mut body, "gpt-5.4").unwrap();
    assert_eq!(body["text"]["verbosity"], "low");
    assert!(body["text"].get("format").is_none());

    // GPT 目标带有 format 时合入 verbosity
    let mut body = json!({
        "model": "test",
        "output_config": {"format": {
            "type": "json_schema",
            "schema": {"type": "object"}
        }},
        "messages": []
    });
    convert_to_openai_responses(&mut body, "gpt-5.4").unwrap();
    assert_eq!(body["text"]["verbosity"], "low");
    assert_eq!(
        body["text"]["format"]["name"],
        "cli_proxy_structured_output"
    );
}

#[test]
fn test_max_effort_downgraded_to_xhigh() {
    // glm-5.1 注册表支持到 xhigh,max 自动降级
    for adaptive in [true, false] {
        let mut body = json!({
            "model": "test",
            "output_config": {"effort": "max"},
            "messages": []
        });
        if adaptive {
            body["thinking"] = json!({"type": "adaptive"});
        }
        convert_to_openai_responses_with(&mut body, "glm-5.1", &glm51_registry()).unwrap();
        assert_eq!(body["reasoning"]["effort"], "xhigh", "adaptive={adaptive}");
    }
}

#[test]
fn test_service_tier_fast_is_priority() {
    for (field, model) in [("speed", "test-model"), ("service_tier", "gpt-5.6-terra")] {
        let mut body = json!({"model": "test", "messages": []});
        body[field] = json!("fast");
        convert_to_openai_responses(&mut body, model).unwrap();
        assert_eq!(body["service_tier"], "priority", "{field}: {model}");
    }
}

#[test]
fn test_codex_fixed_fields() {
    let mut body = json!({"model": "test", "messages": []});
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    // 无 stream 字段默认非流(对齐 Anthropic API 语义)
    assert_eq!(body["stream"], false);
    assert_eq!(body["store"], false);
    assert_eq!(body["include"][0], "reasoning.encrypted_content");
    // 无工具时三删,parallel_tool_calls 不发(对齐 CPA)
    assert!(body.get("parallel_tool_calls").is_none());
}

#[test]
fn test_parallel_tool_calls_disabled() {
    let mut body = json!({
        "model": "test",
        "messages": [],
        "tool_choice": {"type": "auto", "disable_parallel_tool_use": true},
        "tools": [{"name": "f", "input_schema": {"type": "object"}}]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["parallel_tool_calls"], false);
}

#[test]
fn test_no_tools_drops_tool_fields() {
    // 无工具时三删(对齐 CPA normalizeXAIToolChoiceForTools)
    let mut body = json!({"model": "test", "messages": []});
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert!(body.get("tools").is_none());
    assert!(body.get("tool_choice").is_none());
    assert!(body.get("parallel_tool_calls").is_none());

    // 空 tools 数组同样三删
    let mut body2 = json!({"model": "test", "messages": [], "tools": []});
    convert_to_openai_responses(&mut body2, "test-model").unwrap();
    assert!(body2.get("tools").is_none());
    assert!(body2.get("tool_choice").is_none());
    assert!(body2.get("parallel_tool_calls").is_none());

    // 有工具时保留三者
    let mut body3 = json!({
        "model": "test",
        "messages": [],
        "tools": [{"name": "search", "input_schema": {"type": "object"}}]
    });
    convert_to_openai_responses(&mut body3, "test-model").unwrap();
    assert!(body3.get("tools").is_some());
    assert_eq!(body3["tool_choice"], "auto");
    assert_eq!(body3["parallel_tool_calls"], true);
}

#[test]
fn test_sampling_params_not_passed_through() {
    // 采样参数不透传(对齐 CPA:claude 入站不 preserve;
    // CC max_tokens=64000 透传超 grok 上限会 400 死循环)
    let mut body = json!({
        "model": "test",
        "messages": [],
        "max_tokens": 64000,
        "temperature": 0.7,
        "top_p": 0.9,
        "top_k": 40
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert!(body.get("max_output_tokens").is_none());
    assert!(body.get("temperature").is_none());
    assert!(body.get("top_p").is_none());
    assert!(body.get("top_k").is_none());
}

#[test]
fn test_pure_const_union_to_enum() {
    // ≥8 纯 const 分支(允许 description/title)→ 替换为 enum
    let branches: Vec<Value> = (0..9)
        .map(|i| json!({"const": i, "title": format!("t{i}")}))
        .collect();
    let mut params = json!({"properties": {"kind": {"oneOf": branches}}});
    simplify_pure_const_unions(&mut params);
    let prop = &params["properties"]["kind"];
    assert!(prop.get("oneOf").is_none());
    assert_eq!(prop["enum"], serde_json::json!([0, 1, 2, 3, 4, 5, 6, 7, 8]));
}

#[test]
fn test_pure_const_union_guards() {
    let branches: Vec<Value> = (0..9)
        .map(|i| json!({"const": i, "title": format!("t{i}")}))
        .collect();
    // 分支数不足阈值:不动
    let mut params = json!({"properties": {"kind": {"oneOf": branches[..7].to_vec()}}});
    simplify_pure_const_unions(&mut params);
    assert!(params["properties"]["kind"].get("oneOf").is_some());

    // 分支含其他约束键(type):不动
    let mut guarded: Vec<Value> = (0..8)
        .map(|i| json!({"const": i, "type": "string"}))
        .collect();
    guarded[0] = json!({"const": 0, "type": "string"});
    let mut params = json!({"properties": {"kind": {"anyOf": guarded}}});
    simplify_pure_const_unions(&mut params);
    assert!(params["properties"]["kind"].get("anyOf").is_some());

    // 语义值重复(1.5 与 1.50 同值):不动
    let dup: Vec<Value> = (0..7)
        .map(|i| json!({"const": i}))
        .chain([json!({"const": "x"})])
        .chain([json!({"const": "x"})])
        .collect();
    let mut params = json!({"properties": {"kind": {"oneOf": dup}}});
    simplify_pure_const_unions(&mut params);
    assert!(params["properties"]["kind"].get("oneOf").is_some());

    // 同时带 oneOf 与 anyOf:不动
    let both = json!({"properties": {"kind": {
        "oneOf": branches,
        "anyOf": branches
    }}});
    let mut params = both;
    simplify_pure_const_unions(&mut params);
    assert!(params["properties"]["kind"].get("oneOf").is_some());
    assert!(params["properties"]["kind"].get("anyOf").is_some());
}

#[test]
fn test_pure_const_union_existing_enum() {
    // 已有 enum 且与 union 语义一致:仅删 union
    let branches: Vec<Value> = (0..9).map(|i| json!({"const": i})).collect();
    let mut params = json!({"properties": {"kind": {
        "oneOf": branches,
        "enum": [8, 7, 6, 5, 4, 3, 2, 1, 0]
    }}});
    simplify_pure_const_unions(&mut params);
    let prop = &params["properties"]["kind"];
    assert!(prop.get("oneOf").is_none());
    assert_eq!(prop["enum"], serde_json::json!([8, 7, 6, 5, 4, 3, 2, 1, 0]));

    // enum 不一致:整组不动
    let branches: Vec<Value> = (0..9).map(|i| json!({"const": i})).collect();
    let mut params = json!({"properties": {"kind": {
        "oneOf": branches,
        "enum": [0, 1, 2, 3, 4, 5, 6, 7, 99]
    }}});
    simplify_pure_const_unions(&mut params);
    assert!(params["properties"]["kind"].get("oneOf").is_some());
}

#[test]
fn test_pure_const_union_numeric_precision() {
    // 大整数分支逐字保留(arbitrary_precision,无精度损失)
    let raw = "9007199254740993";
    let branches: Vec<Value> = (0..8)
        .map(|i| {
            let token = if i == 7 {
                raw.to_string()
            } else {
                i.to_string()
            };
            serde_json::from_str::<Value>(&format!("{{\"const\": {token}}}")).unwrap()
        })
        .collect();
    let mut params = json!({"properties": {"id": {"oneOf": branches}}});
    simplify_pure_const_unions(&mut params);
    assert_eq!(
        params["properties"]["id"]["enum"][7].to_string(),
        raw.to_string()
    );
}

#[test]
fn test_strict_only_when_simplified() {
    // strict 恒设 false(对齐 CPA ConvertClaudeRequestToCodex:
    // strict != false 即强制 false,claude 入站路径无 xAI 后处理层)
    let mut body = json!({
        "model": "test",
        "messages": [],
        "tools": [{
            "name": "search",
            "input_schema": {
                "type": "object",
                "properties": {"q": {"type": "string"}}
            }
        }]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["tools"][0]["strict"], false);

    // root union 非 object-only 被简化:同样 strict=false
    let mut body2 = json!({
        "model": "test",
        "messages": [],
        "tools": [{
            "name": "search",
            "input_schema": {
                "type": "object",
                "anyOf": [{"type": "string"}, {"type": "object"}]
            }
        }]
    });
    convert_to_openai_responses(&mut body2, "test-model").unwrap();
    assert_eq!(body2["tools"][0]["strict"], false);
}

#[test]
fn test_stop_removed() {
    // responses 不支持 stop,转换后删除(对齐 CPA sanitizeXAIResponsesBody)
    let mut body = json!({
        "model": "test",
        "messages": [],
        "stop_sequences": ["\n\n"]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert!(body.get("stop").is_none());
}

#[test]
fn test_tool_choice_mappings() {
    let mut body = json!({
        "model": "test",
        "messages": [],
        "tool_choice": {"type": "any"},
        "tools": [{"name": "f", "input_schema": {"type": "object"}}]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["tool_choice"], "required");

    let mut body2 = json!({
        "model": "test",
        "messages": [],
        "tool_choice": {"type": "tool", "name": "search"},
        "tools": [{"name": "search", "input_schema": {"type": "object"}}]
    });
    convert_to_openai_responses(&mut body2, "test-model").unwrap();
    assert_eq!(body2["tool_choice"]["type"], "function");
    assert_eq!(body2["tool_choice"]["name"], "search");

    // 命名 choice 指向未声明工具 → 降级 auto
    let mut body3 = json!({
        "model": "test",
        "messages": [],
        "tool_choice": {"type": "tool", "name": "ghost"},
        "tools": [{"name": "search", "input_schema": {"type": "object"}}]
    });
    convert_to_openai_responses(&mut body3, "test-model").unwrap();
    assert_eq!(body3["tool_choice"], "auto");
}

#[test]
fn test_web_search_tool_mapping() {
    let mut body = json!({
        "model": "test",
        "messages": [],
        "tools": [
            {"type": "web_search_20250305", "name": "web"},
            {"type": "function", "name": "f", "input_schema": {"type": "object"}}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["tools"][0]["type"], "web_search");
    assert_eq!(body["tools"][1]["type"], "function");
    // 对齐 CPA:映射 web_search 时 include 追加 sources
    assert_eq!(
        body["include"].as_array().unwrap(),
        &vec![
            json!("reasoning.encrypted_content"),
            json!("web_search_call.action.sources")
        ]
    );
}

#[test]
fn test_include_without_web_search_omits_sources() {
    let mut body = json!({
        "model": "test",
        "messages": [],
        "tools": [{"type": "function", "name": "f", "input_schema": {"type": "object"}}]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(
        body["include"].as_array().unwrap(),
        &vec![json!("reasoning.encrypted_content")]
    );
}

#[test]
fn test_web_search_tool_choice() {
    let mut body = json!({
        "model": "test",
        "messages": [],
        "tool_choice": {"type": "tool", "name": "web"},
        "tools": [{"type": "web_search_20250305", "name": "web"}]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["tool_choice"]["type"], "web_search");
}

/// 对齐 grok-build tool_overrides:xAI filters 用 excluded_domains,
/// OpenAI 用 blocked_domains;allowed 与 blocked 并存按 allowed 优先
#[test]
fn test_web_search_blocked_domains_mapping() {
    let mut body = json!({
        "model": "test",
        "messages": [],
        "tools": [{"type": "web_search_20250305", "name": "web",
                    "blocked_domains": ["a.com", "b.com"]}]
    });
    convert_to_openai_responses(&mut body, "grok-4.6").unwrap();
    assert_eq!(body["tools"][0]["filters"]["excluded_domains"][0], "a.com");

    let mut body = json!({
        "model": "test",
        "messages": [],
        "tools": [{"type": "web_search_20250305", "name": "web",
                    "blocked_domains": ["a.com"]}]
    });
    convert_to_openai_responses(&mut body, "gpt-5.6-terra").unwrap();
    assert_eq!(body["tools"][0]["filters"]["blocked_domains"][0], "a.com");

    // 并存:allowed 优先,不产出 excluded/blocked
    let mut body = json!({
        "model": "test",
        "messages": [],
        "tools": [{"type": "web_search_20250305", "name": "web",
                    "allowed_domains": ["x.com"], "blocked_domains": ["a.com"]}]
    });
    convert_to_openai_responses(&mut body, "grok-4.6").unwrap();
    assert_eq!(body["tools"][0]["filters"]["allowed_domains"][0], "x.com");
    assert!(
        body["tools"][0]["filters"]
            .get("excluded_domains")
            .is_none()
    );
}

#[test]
fn test_system_role_message_reminder() {
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "system", "content": "procedural note"},
            {"role": "user", "content": "hi"}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["input"][0]["type"], "message");
    assert_eq!(body["input"][0]["role"], "user");
    assert!(
        body["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("<system-reminder>")
    );
}

#[test]
fn test_image_block_to_data_url() {
    let mut body = json!({
        "model": "test",
        "messages": [{
            "role": "user",
            "content": [{
                "type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": "aGVsbG8="}
            }]
        }]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["input"][0]["type"], "message");
    assert_eq!(
        body["input"][0]["content"][0]["image_url"],
        "data:image/png;base64,aGVsbG8="
    );
}

#[test]
fn test_image_block_url_and_file_id() {
    // 对齐 CPA claudeImageInputPart:http(s) url 透传、file_id 走 file_id 字段
    let mut body = json!({
        "model": "test",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "image", "source": {"type": "url", "url": "https://example.com/a.png"}},
                {"type": "image", "source": {"type": "file", "file_id": "file-img-1"}},
                {"type": "image", "source": {"type": "url", "url": "ftp://bad.example/x"}},
                {"type": "image", "source": {"type": "file", "file_id": ""}},
                {"type": "text", "text": "ok"}
            ]
        }]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    let content = body["input"][0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 3);
    assert_eq!(content[0]["type"], "input_image");
    assert_eq!(content[0]["image_url"], "https://example.com/a.png");
    assert_eq!(content[1]["type"], "input_image");
    assert_eq!(content[1]["file_id"], "file-img-1");
    assert_eq!(content[2]["type"], "input_text");
}

#[test]
fn test_is_http_url_edge_cases() {
    use crate::convert::to_openai_responses::messages::is_http_url;
    // 有效 http(s) URL
    assert!(is_http_url("http://example.com"));
    assert!(is_http_url("https://example.com/path"));
    assert!(is_http_url(" https://example.com ")); // trim
    assert!(is_http_url("HTTP://EXAMPLE.COM")); // 大小写不敏感

    // 无效场景
    assert!(!is_http_url("ftp://example.com")); // 非 http(s)
    assert!(!is_http_url("http://")); // 空 host
    assert!(!is_http_url("http://  ")); // 空白 host
    assert!(!is_http_url("relative/path")); // 相对路径
    assert!(!is_http_url("mailto:user@example.com")); // 其他 scheme
    assert!(!is_http_url("")); // 空字符串
    assert!(!is_http_url("not a url")); // 非 URL
}

#[test]
fn test_document_block_to_input_file() {
    // 对齐 CPA TestConvertClaudeRequestToCodex_PreservesBase64PDFDocumentContent
    let mut body = json!({
        "model": "test",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "before"},
                {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0xLjQK"}},
                {"type": "text", "text": "after"}
            ]
        }]
    });
    convert_to_openai_responses(&mut body, "gpt-5.6-sol").unwrap();
    // input[0] = developer (adapter), input[1] = user message
    let content = body["input"][1]["content"].as_array().unwrap();
    assert_eq!(content.len(), 3);
    assert_eq!(content[0]["type"], "input_text");
    assert_eq!(content[0]["text"], "before");
    assert_eq!(content[1]["type"], "input_file");
    assert_eq!(
        content[1]["file_data"],
        "data:application/pdf;base64,JVBERi0xLjQK"
    );
    assert_eq!(content[1]["filename"], "document.pdf");
    assert_eq!(content[2]["type"], "input_text");
    assert_eq!(content[2]["text"], "after");
}

#[test]
fn test_document_non_pdf_or_non_base64_ignored() {
    let mut body = json!({
        "model": "test",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "document", "source": {"type": "url", "url": "https://example.com/doc.pdf"}},
                {"type": "document", "source": {"type": "base64", "media_type": "text/plain", "data": "aGVsbG8="}},
                {"type": "text", "text": "only text"}
            ]
        }]
    });
    convert_to_openai_responses(&mut body, "gpt-5.6-sol").unwrap();
    // input[0] = developer, input[1] = user message
    let content = body["input"][1]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "input_text");
    assert_eq!(content[0]["text"], "only text");
}

#[test]
fn test_container_upload_maps_like_document() {
    // container_upload 与 document 同路径 → input_file(仅 base64 PDF)
    let mut body = json!({
        "model": "test",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "container_upload", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0="}},
                {"type": "text", "text": "after"}
            ]
        }]
    });
    convert_to_openai_responses(&mut body, "gpt-5.6-sol").unwrap();
    let content = body["input"][1]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "input_file");
    assert_eq!(
        content[0]["file_data"],
        "data:application/pdf;base64,JVBERi0="
    );
    assert_eq!(content[0]["filename"], "document.pdf");
    assert_eq!(content[1]["text"], "after");
}

#[test]
fn test_tool_result_array_output() {
    let mut body = json!({
        "model": "test",
        "messages": [{
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "t1",
                "content": [
                    {"type": "text", "text": "result"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "aGVsbG8="}}
                ]
            }]
        }]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    // 孤儿(无 tool_use):文本转 user text,图片进随后的 user message
    assert_eq!(body["input"][0]["type"], "message");
    assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
    assert_eq!(body["input"][0]["content"][0]["text"], "result");
    assert_eq!(body["input"][1]["type"], "message");
    assert_eq!(body["input"][1]["role"], "user");
    let parts = body["input"][1]["content"].as_array().unwrap();
    assert_eq!(parts[0]["type"], "input_image");
}

#[test]
fn test_tool_result_multi_text_array_joined() {
    let mut body = json!({
        "model": "test",
        "messages": [{
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "t1",
                "content": [
                    {"type": "text", "text": "line1"},
                    {"type": "text", "text": "line2"}
                ]
            }]
        }]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["input"][0]["type"], "message");
    let parts = body["input"][0]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["text"], "line1");
    assert_eq!(parts[1]["text"], "line2");
}

#[test]
fn test_tool_result_image_only_orphan_dropped() {
    // 只有图片的孤儿 tool_result:无文本 part 不发独立项,
    // 图片仍进随后的 user message
    let mut body = json!({
        "model": "test",
        "messages": [{
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "t1",
                "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "aGVsbG8="}}
                ]
            }]
        }]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["input"][0]["type"], "message");
    assert_eq!(body["input"][0]["content"][0]["type"], "input_image");
}

#[test]
fn test_long_call_id_shortened() {
    let long_id = "toolu_".to_string() + &"x".repeat(80);
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": long_id, "name": "f", "input": {}}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert!(body["input"][0]["call_id"].as_str().unwrap().len() <= 64);
}

#[test]
fn test_empty_message_content_dropped() {
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "user", "content": null},
            {"role": "user"},
            {"role": "user", "content": ""},
            {"role": "assistant", "content": ""},
            {"role": "user", "content": []},
            {"role": "user", "content": "keep"}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 1);
    assert_eq!(input[0]["content"][0]["text"], "keep");
}

#[test]
fn test_message_flushed_before_function_call() {
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "text", "text": "let me check"},
                {"type": "tool_use", "id": "t1", "name": "search", "input": {}}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    assert_eq!(body["input"][0]["type"], "message");
    assert_eq!(body["input"][0]["content"][0]["text"], "let me check");
    assert_eq!(body["input"][1]["type"], "function_call");
}

#[test]
fn test_redacted_thinking_empty_data_skipped() {
    // redacted_thinking 块跳过后,后续 text 块仍正常处理为 message
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "redacted_thinking", "data": ""},
                {"type": "text", "text": "result"}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "gpt-5").unwrap();
    // input[0] = developer, input[1] = message
    assert_eq!(body["input"].as_array().unwrap().len(), 2);
    assert_eq!(body["input"][1]["type"], "message");
    assert_eq!(body["input"][1]["content"][0]["text"], "result");
}

#[test]
fn test_grok_rejects_foreign_signatures() {
    // Grok 目标应拒绝 GPT/Claude/Gemini 签名(防止上游 400)
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "t1", "signature": "gAAAA-gpt-fernet"},
                {"type": "thinking", "thinking": "t2", "signature": "Cais-claude"},
                {"type": "thinking", "thinking": "t3", "signature": "Egemini"},
                {"type": "text", "text": "answer"}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "grok-4.6").unwrap();
    let input = body["input"].as_array().unwrap();
    // grok 注入 developer,message 包含 text 内容,所有外来签名被过滤
    assert_eq!(input.len(), 2);
    assert_eq!(input[0]["role"], "developer");
    assert_eq!(input[1]["type"], "message");
    assert_eq!(input[1]["role"], "assistant");
    assert_eq!(input[1]["content"][0]["text"], "answer");
    // 无 reasoning 项(签名全部过滤)
    assert!(!input.iter().any(|i| i["type"] == "reasoning"));
}

#[test]
fn test_gpt_compatible_signature() {
    // 对齐 CPA codex_claude_request.appendReasoningContent
    const VALID: &str = "gAAAAAAAAAAAAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSYnKCkqKywtLi8wMTIzNDU2Nzg5Ojs8PT4_QA";
    // GPT 目标:Fernet 形状通过,provider 前缀被剥掉
    assert_eq!(
        gpt_compatible_signature(Some(VALID), "gpt-5"),
        Some(VALID.to_string())
    );
    let prefixed = format!("gpt#{VALID}");
    assert_eq!(
        gpt_compatible_signature(Some(&prefixed), "gpt-5"),
        Some(VALID.to_string())
    );
    // 非 GPT 信封、空签名、缺字段一律丢弃
    assert_eq!(gpt_compatible_signature(Some("Cais-claude"), "gpt-5"), None);
    assert_eq!(gpt_compatible_signature(Some("gAAAA-short"), "gpt-5"), None);
    assert_eq!(gpt_compatible_signature(Some(""), "gpt-5"), None);
    assert_eq!(gpt_compatible_signature(None, "gpt-5"), None);
    // grok 目标:无信封高熵 blob 通过
    let mut opaque = vec![0u8; 64];
    for (i, byte) in opaque.iter_mut().enumerate() {
        *byte = (i * 7 % 256) as u8;
    }
    let grok = base64::engine::general_purpose::STANDARD_NO_PAD.encode(&opaque);
    assert_eq!(
        gpt_compatible_signature(Some(&grok), "grok-4.6"),
        Some(grok.clone())
    );
    // CPA 先无条件试 GPT 兼容,再看 grok:合法 Fernet 对 grok 目标同样保留
    assert_eq!(
        gpt_compatible_signature(Some(VALID), "grok-beta"),
        Some(VALID.to_string())
    );
    // 非 grok 目标不接受无信封 blob
    assert_eq!(gpt_compatible_signature(Some(&grok), "gpt-5"), None);
}

#[test]
fn test_responses_tool_pairing_across_system_message() {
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
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    let input = body["input"].as_array().unwrap();
    // 验证时序:
    // 0: function_call(t1)
    // 1: function_call(t2)
    // 2: function_call_output(t1) - 对齐重排到前
    // 3: function_call_output(t2)
    // 4: message(user, system-reminder) - 延后发射
    // 5: message(user, next instruction) - 正文
    assert_eq!(input[0]["type"], "function_call");
    assert_eq!(input[0]["call_id"], "t1");
    assert_eq!(input[1]["type"], "function_call");
    assert_eq!(input[1]["call_id"], "t2");
    assert_eq!(input[2]["type"], "function_call_output");
    assert_eq!(input[2]["call_id"], "t1");
    assert_eq!(input[3]["type"], "function_call_output");
    assert_eq!(input[3]["call_id"], "t2");
    assert_eq!(input[4]["type"], "message");
    assert_eq!(input[4]["role"], "user");
    assert!(
        input[4]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("<system-reminder>")
    );
    assert_eq!(input[5]["type"], "message");
    assert_eq!(input[5]["role"], "user");
    assert_eq!(input[5]["content"][0]["text"], "next instruction");
}

#[test]
fn test_strip_dialect_keywords_from_tool_schema() {
    // 对齐 CPA 7fac6b15:递归删除 $schema/$id
    let mut body = json!({
        "model": "test",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{
            "name": "example",
            "input_schema": {
                "$schema": "http://json-schema.org/draft-07/schema#",
                "$id": "https://example.com/schema",
                "type": "object",
                "properties": {
                    "nested": {
                        "$schema": "http://json-schema.org/draft-07/schema#",
                        "type": "string"
                    }
                },
                "anyOf": [{
                    "$id": "branch1",
                    "type": "object"
                }]
            }
        }]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    let params = &body["tools"][0]["parameters"];
    assert!(params.get("$schema").is_none());
    assert!(params.get("$id").is_none());
    assert!(params["properties"]["nested"].get("$schema").is_none());
    assert!(params["anyOf"][0].get("$id").is_none());
}

#[test]
fn test_strips_unique_items_from_tool_schema() {
    // 对齐 CPA 6faa8d20 TestNormalizeCodexToolSchemasDoc_StripsUniqueItems
    let mut body = json!({
        "model": "test",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{
            "name": "t",
            "input_schema": {
                "type": "object",
                "uniqueItems": true,
                "properties": {
                    "options": {"type": "array", "items": {"type": "string"}, "uniqueItems": true},
                    "nested": {
                        "type": "array",
                        "uniqueItems": false,
                        "items": {"type": "array", "items": {"type": "string"}, "uniqueItems": true}
                    },
                    "union": {"anyOf": [
                        {"type": "array", "items": {"type": "string"}, "uniqueItems": true},
                        {"type": "null"}
                    ]},
                    "uniqueItems": {"type": "boolean", "description": "literal property"},
                    "user_data": {
                        "type": "object",
                        "default": {"uniqueItems": true},
                        "enum": [{"uniqueItems": true}]
                    }
                },
                "additionalProperties": {"type": "array", "items": {"type": "string"}, "uniqueItems": true},
                "$defs": {"tags": {"type": "array", "items": {"type": "string"}, "uniqueItems": true}}
            }
        }]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    let p = &body["tools"][0]["parameters"];
    assert!(p.get("uniqueItems").is_none());
    let props = &p["properties"];
    assert!(props["options"].get("uniqueItems").is_none());
    assert_eq!(props["options"]["items"]["type"], "string");
    assert!(props["nested"].get("uniqueItems").is_none());
    assert!(props["nested"]["items"].get("uniqueItems").is_none());
    assert!(props["union"]["anyOf"][0].get("uniqueItems").is_none());
    assert!(p["additionalProperties"].get("uniqueItems").is_none());
    if let Some(defs) = p.get("$defs") {
        assert!(defs["tags"].get("uniqueItems").is_none());
    }
    // 字面 properties.uniqueItems 与实例数据保留
    assert_eq!(props["uniqueItems"]["type"], "boolean");
    assert_eq!(props["user_data"]["default"]["uniqueItems"], true);
    assert_eq!(props["user_data"]["enum"][0]["uniqueItems"], true);
}

#[test]
fn test_tool_schema_union_type_array_keeps_properties() {
    // 对齐 CPA 7fac6b15:type 数组 ["object","null"] 保留,仅补 properties
    let mut body = json!({
        "model": "test",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [
            {"name": "u", "input_schema": {"type": ["object", "null"]}},
            {"name": "s", "input_schema": {"type": "string"}}
        ]
    });
    convert_to_openai_responses(&mut body, "test-model").unwrap();
    let union = &body["tools"][0]["parameters"];
    assert_eq!(union["type"], json!(["object", "null"]));
    assert_eq!(union["properties"], json!({}));
    // 字符串 type 非 object:type 原样,不补 properties
    let scalar = &body["tools"][1]["parameters"];
    assert_eq!(scalar["type"], "string");
    assert!(scalar.get("properties").is_none());
}

#[test]
fn test_strips_out_of_range_int64_bounds() {
    // 对齐 CPA 57d005fe TestNormalizeCodexToolSchemas_StripsOutOfRangeInt64Bounds
    // 必须 from_str 保留 arbitrary_precision 数字字面量,不能用 json! 宏(会丢精度)
    let schema: Value = serde_json::from_str(
        r#"{
            "type": "object",
            "properties": {
                "options": {
                    "type": "object",
                    "properties": {
                        "seed": {
                            "type": "integer",
                            "minimum": 0,
                            "maximum": 18446744073709552000
                        },
                        "over_max_int64": {
                            "type": "integer",
                            "minimum": -9223372036854775809,
                            "maximum": 9223372036854775808,
                            "exclusiveMinimum": -9223372036854775809,
                            "exclusiveMaximum": 9223372036854775808
                        },
                        "exact_int64_limits": {
                            "type": "integer",
                            "minimum": -9223372036854775808,
                            "maximum": 9223372036854775807,
                            "exclusiveMinimum": -9223372036854775808,
                            "exclusiveMaximum": 9223372036854775807
                        },
                        "float_bounds": {
                            "type": "number",
                            "minimum": -0.5,
                            "maximum": 3.14,
                            "exclusiveMinimum": 0.25,
                            "exclusiveMaximum": 99.95
                        },
                        "scientific_bounds": {
                            "type": "number",
                            "minimum": 1e5,
                            "maximum": 1e100,
                            "exclusiveMinimum": -1.8446744073709552e+19,
                            "exclusiveMaximum": 18446744073709552000.0
                        },
                        "high_precision_fraction": {
                            "type": "number",
                            "maximum": 18446744073709552000.00000000000000000000000000000000000000000000000000000000000000000000000000000001
                        },
                        "extreme_exponents": {
                            "type": "number",
                            "minimum": 1.1e-9223372036854775808,
                            "maximum": 10e9223372036854775807
                        },
                        "user_data": {
                            "type": "object",
                            "default": {
                                "maximum": 18446744073709552000
                            },
                            "enum": [
                                {"maximum": 18446744073709552000}
                            ]
                        },
                        "maximum": {
                            "type": "integer",
                            "minimum": 0
                        }
                    }
                }
            },
            "$defs": {
                "uint64_id": {
                    "type": "integer",
                    "maximum": 18446744073709551615
                }
            }
        }"#,
    )
    .unwrap();

    let out = normalize_tool_parameters(&schema);
    let opts = &out["properties"]["options"]["properties"];

    // Issue #6579: u64::MAX 量级 bound 删除,minimum:0 与 type 保留
    assert!(opts["seed"].get("maximum").is_none());
    assert_eq!(opts["seed"]["minimum"].as_number().unwrap().as_str(), "0");
    assert_eq!(opts["seed"]["type"], "integer");

    // 四个 bound 关键字均超 int64 → 删除
    for kw in ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"] {
        assert!(
            opts["over_max_int64"].get(kw).is_none(),
            "expected over_max_int64.{kw} removed"
        );
    }

    // 精确 int64 边界保留(arbitrary_precision 字面量)
    assert_eq!(
        opts["exact_int64_limits"]["minimum"]
            .as_number()
            .unwrap()
            .as_str(),
        "-9223372036854775808"
    );
    assert_eq!(
        opts["exact_int64_limits"]["maximum"]
            .as_number()
            .unwrap()
            .as_str(),
        "9223372036854775807"
    );
    assert_eq!(
        opts["exact_int64_limits"]["exclusiveMinimum"]
            .as_number()
            .unwrap()
            .as_str(),
        "-9223372036854775808"
    );
    assert_eq!(
        opts["exact_int64_limits"]["exclusiveMaximum"]
            .as_number()
            .unwrap()
            .as_str(),
        "9223372036854775807"
    );

    // 分数 float bound 保留
    assert_eq!(
        opts["float_bounds"]["minimum"]
            .as_number()
            .unwrap()
            .as_str(),
        "-0.5"
    );
    assert_eq!(
        opts["float_bounds"]["maximum"]
            .as_number()
            .unwrap()
            .as_str(),
        "3.14"
    );

    // 科学计数:范围内保留,超范围删除
    // serde_json arbitrary_precision 可能把 1e5 规范成 1e+5;语义同 CPA 保留 in-range
    let sci_min = opts["scientific_bounds"]["minimum"]
        .as_number()
        .unwrap()
        .as_str();
    assert!(
        sci_min == "1e5" || sci_min == "1e+5",
        "expected scientific_bounds.minimum preserved as 1e5/1e+5, got {sci_min}"
    );
    for kw in ["maximum", "exclusiveMinimum", "exclusiveMaximum"] {
        assert!(
            opts["scientific_bounds"].get(kw).is_none(),
            "expected scientific_bounds.{kw} removed"
        );
    }

    // 高精度非整数不得被当成整数丢掉
    let want_high = "18446744073709552000.00000000000000000000000000000000000000000000000000000000000000000000000000000001";
    assert_eq!(
        opts["high_precision_fraction"]["maximum"]
            .as_number()
            .unwrap()
            .as_str(),
        want_high
    );

    // 极端指数:负向超大指数保留,正向超大指数删除
    assert_eq!(
        opts["extreme_exponents"]["minimum"]
            .as_number()
            .unwrap()
            .as_str(),
        "1.1e-9223372036854775808"
    );
    assert!(opts["extreme_exponents"].get("maximum").is_none());

    // default/enum 用户数据与名为 maximum 的 property 不动
    assert_eq!(
        opts["user_data"]["default"]["maximum"]
            .as_number()
            .unwrap()
            .as_str(),
        "18446744073709552000"
    );
    assert_eq!(
        opts["user_data"]["enum"][0]["maximum"]
            .as_number()
            .unwrap()
            .as_str(),
        "18446744073709552000"
    );
    assert_eq!(opts["maximum"]["type"], "integer");

    // $defs 子 schema 同样剥离
    assert!(out["$defs"]["uint64_id"].get("maximum").is_none());

    // 幂等
    let again = normalize_tool_parameters(&out);
    assert_eq!(again, out);
}

// --- 会话中途 tool_addition(对齐 CPA 12d97cfe) ---

fn tool_addition_def(name: &str) -> Value {
    json!({"type": "tool_addition", "tool": {"type": "tool_definition", "definition": {
        "name": name,
        "description": format!("{name} desc"),
        "input_schema": {"type": "object", "properties": {"x": {"type": "string"}}}
    }}})
}

fn additional_tools_items(body: &Value) -> Vec<&Value> {
    body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["type"] == "additional_tools")
        .collect()
}

#[test]
fn test_tool_addition_emits_additional_tools_in_place() {
    let mut body = json!({
        "model": "test",
        "tools": [{"name": "Read", "input_schema": {"type": "object", "properties": {}}}],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "system", "content": [
                {"type": "text", "text": "Handback is now available."},
                tool_addition_def("SubagentHandback")
            ]},
            {"role": "user", "content": "go"}
        ]
    });
    convert_to_openai_responses(&mut body, "gpt-5.5").unwrap();
    let input = body["input"].as_array().unwrap();
    let pos = input
        .iter()
        .position(|i| i["type"] == "additional_tools")
        .unwrap();
    // reminder 文本保留在 additional_tools 之前
    assert_eq!(input[pos - 1]["role"], "user");
    assert!(
        input[pos - 1]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Handback is now available.")
    );
    assert_eq!(input[pos]["role"], "developer");
    let tools = input[pos]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "SubagentHandback");
    assert_eq!(tools[0]["type"], "function");
    // 后续 user 消息在其后
    assert_eq!(input[pos + 1]["content"][0]["text"], "go");
    // 顶层 tools 不变
    let top = body["tools"].as_array().unwrap();
    assert_eq!(top.len(), 1);
    assert_eq!(top[0]["name"], "Read");
}

#[test]
fn test_tool_addition_deferred_after_pending_tool_result() {
    let mut body = json!({
        "model": "test",
        "tools": [{"name": "Read", "input_schema": {"type": "object", "properties": {}}}],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "call_1", "name": "Read", "input": {}}
            ]},
            {"role": "system", "content": [tool_addition_def("Late")]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "ok"}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "gpt-5.5").unwrap();
    let types: Vec<&str> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["type"].as_str().unwrap())
        .collect();
    let call = types.iter().position(|t| *t == "function_call").unwrap();
    assert_eq!(types[call + 1], "function_call_output");
    assert_eq!(types[call + 2], "additional_tools");
}

#[test]
fn test_tool_addition_long_name_shortened_and_reverse_mapped() {
    let long = format!("mcp__server__{}", "a".repeat(70));
    let mut body = json!({
        "model": "test",
        "tools": [{"name": "Read", "input_schema": {"type": "object", "properties": {}}}],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "system", "content": [tool_addition_def(&long)]},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "call_1", "name": long, "input": {}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "ok"}
            ]}
        ]
    });
    let reverse = convert_to_openai_responses(&mut body, "gpt-5.5").unwrap();
    let items = additional_tools_items(&body);
    let short = items[0]["tools"][0]["name"].as_str().unwrap().to_string();
    assert!(short.len() <= 64);
    assert_ne!(short, long);
    assert_eq!(reverse.get(&short), Some(&long));
    // 历史 tool_use 用同一缩名
    let call = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call")
        .unwrap();
    assert_eq!(call["name"], short);
    // 顶层工具缩名不受影响
    assert_eq!(reverse.get("Read").map(String::as_str), Some("Read"));
}

#[test]
fn test_tool_reference_and_removal_ignored_text_kept() {
    let mut body = json!({
        "model": "test",
        "tools": [{"name": "Deferred", "defer_loading": true,
                   "input_schema": {"type": "object", "properties": {}}}],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "system", "content": [
                {"type": "text", "text": "tools changed"},
                {"type": "tool_addition", "tool": {"type": "tool_reference", "name": "Deferred"}},
                {"type": "tool_removal", "tool": {"type": "tool_reference", "name": "Old"}}
            ]}
        ]
    });
    convert_to_openai_responses(&mut body, "gpt-5.5").unwrap();
    assert!(additional_tools_items(&body).is_empty());
    let texts: Vec<&str> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["content"][0]["text"].as_str())
        .collect();
    assert!(texts.iter().any(|t| t.contains("tools changed")));
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
}

#[test]
fn test_tool_addition_duplicate_names_last_wins_and_map_dedup() {
    let mut second = tool_addition_def("Dup");
    second["tool"]["definition"]["description"] = json!("second");
    let mut body = json!({
        "model": "test",
        "tools": [{"name": "Read", "input_schema": {"type": "object", "properties": {}}}],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "system", "content": [tool_addition_def("Dup"), second, tool_addition_def("Read")]}
        ]
    });
    let reverse = convert_to_openai_responses(&mut body, "gpt-5.5").unwrap();
    let items = additional_tools_items(&body);
    let tools = items[0]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "Dup");
    assert_eq!(tools[0]["description"], "second");
    // 与 tools[] 同名不产生 _N 后缀映射
    assert_eq!(tools[1]["name"], "Read");
    assert_eq!(reverse.len(), 2);
    assert_eq!(reverse.get("Read").map(String::as_str), Some("Read"));
}

#[test]
fn test_tool_addition_grok_promoted_to_top_level() {
    let mut body = json!({
        "model": "test",
        "tools": [{"name": "Read", "description": "top", "input_schema": {"type": "object", "properties": {}}}],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "system", "content": [tool_addition_def("Read"), tool_addition_def("Late")]}
        ]
    });
    convert_to_openai_responses(&mut body, "grok-4.3").unwrap();
    assert!(additional_tools_items(&body).is_empty());
    let top = body["tools"].as_array().unwrap();
    let names: Vec<&str> = top.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["Read", "Late"]);
    // 先到者优先:顶层定义保留
    assert_eq!(top[0]["description"], "top");
}

#[test]
fn test_no_tool_addition_no_additional_tools() {
    let mut body = json!({
        "model": "test",
        "tools": [{"name": "Read", "input_schema": {"type": "object", "properties": {}}}],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "system", "content": [{"type": "text", "text": "plain reminder"}]}
        ]
    });
    let reverse = convert_to_openai_responses(&mut body, "gpt-5.5").unwrap();
    assert!(additional_tools_items(&body).is_empty());
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(reverse.len(), 1);
}

#[test]
fn test_tool_addition_schema_normalized() {
    let branches: Vec<Value> = (0..8).map(|i| json!({"const": format!("v{i}")})).collect();
    let mut body = json!({
        "model": "test",
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "system", "content": [{"type": "tool_addition", "tool": {"type": "tool_definition", "definition": {
                "name": "Mode",
                "cache_control": {"type": "ephemeral"},
                "input_schema": {
                    "$schema": "http://json-schema.org/draft-07/schema#",
                    "type": "object",
                    "properties": {"mode": {"anyOf": branches}}
                }
            }}}]}
        ]
    });
    convert_to_openai_responses(&mut body, "gpt-5.5").unwrap();
    let items = additional_tools_items(&body);
    let tool = &items[0]["tools"][0];
    assert_eq!(tool["strict"], false);
    assert!(tool.get("input_schema").is_none());
    assert!(tool.get("cache_control").is_none());
    assert!(tool["parameters"].get("$schema").is_none());
    let mode = &tool["parameters"]["properties"]["mode"];
    assert!(mode.get("anyOf").is_none());
    assert_eq!(mode["enum"].as_array().unwrap().len(), 8);
}

#[test]
fn test_responses_excludes_non_web_search_anthropic_server_tools() {
    let mut body = json!({
        "model": "test",
        "tools": [
            {"type": "web_search_20250305", "name": "web_search"},
            {"type": "web_search_20260999", "name": "web_search_vnext"},
            {"type": "code_execution_20250522", "name": "code_execution"},
            {"type": "web_fetch_20260318", "name": "web_fetch"},
            {"type": "advisor_20260301", "name": "advisor"},
            {"type": "tool_search_tool_regex_20251119", "name": "tool_search_regex"},
            {"type": "tool_search_tool_bm25_20251119", "name": "tool_search_bm25"},
            {"name": "Read", "input_schema": {"type": "object", "properties": {}}}
        ],
        "tool_choice": {"type": "tool", "name": "code_execution"},
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "system", "content": [{
                "type": "tool_addition",
                "tool": {
                    "type": "tool_definition",
                    "definition": {"type": "web_fetch_20250910", "name": "web_fetch_added"}
                }
            }]}
        ]
    });
    let reverse = convert_to_openai_responses(&mut body, "gpt-5.5").unwrap();
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 3, "只应保留两个 web_search 与 Read: {tools:?}");
    assert_eq!(tools[0]["type"], "web_search");
    assert_eq!(tools[1]["type"], "web_search");
    assert_eq!(tools[2]["type"], "function");
    assert_eq!(tools[2]["name"], "Read");
    // 指向已过滤服务端工具的 tool_choice 降级为 auto
    assert_eq!(body["tool_choice"], "auto");
    assert!(
        !reverse
            .values()
            .any(|v| v == "code_execution" || v == "web_fetch")
    );
    assert!(additional_tools_items(&body).is_empty());
    // include 仍包含 web_search_call.action.sources
    let include = body["include"].as_array().unwrap();
    assert!(
        include
            .iter()
            .any(|v| v == "web_search_call.action.sources")
    );
}

#[test]
fn test_responses_all_server_tools_filtered_strips_tool_controls() {
    let mut body = json!({
        "model": "test",
        "tools": [
            {"type": "code_execution_20260521", "name": "code_execution"},
            {"type": "web_fetch_20260209", "name": "web_fetch"}
        ],
        "tool_choice": {"type": "any"},
        "messages": [{"role": "user", "content": "hi"}]
    });
    convert_to_openai_responses(&mut body, "gpt-5.5").unwrap();
    assert!(body.get("tools").is_none());
    assert!(body.get("tool_choice").is_none());
    assert!(body.get("parallel_tool_calls").is_none());
}

#[test]
fn test_tool_result_embedded_pdf_and_url_file_images() {
    let mut body = json!({
        "model": "test",
        "messages": [
            {
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "call_pdf", "name": "Read", "input": {"path": "a.pdf"}},
                    {"type": "tool_use", "id": "call_img", "name": "Fetch", "input": {"url": "x"}}
                ]
            },
            {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "call_pdf",
                        "content": [{
                            "type": "document",
                            "source": {
                                "type": "base64",
                                "media_type": "application/pdf",
                                "data": "JVBERi0xLjQ="
                            }
                        }]
                    },
                    {
                        "type": "tool_result",
                        "tool_use_id": "call_img",
                        "content": [
                            {"type": "text", "text": "fetched"},
                            {"type": "image", "source": {"type": "url", "url": "https://example.com/a.png"}},
                            {"type": "image", "source": {"type": "file", "file_id": "file-123"}}
                        ]
                    }
                ]
            }
        ]
    });
    convert_to_openai_responses(&mut body, "gpt-5.5").unwrap();
    let input = body["input"].as_array().unwrap();
    let pdf_out = input
        .iter()
        .find(|i| i["type"] == "function_call_output" && i["call_id"] == "call_pdf")
        .unwrap();
    // 不得把 base64 PDF 原样 JSON 倾倒为文本 output
    assert_eq!(pdf_out["output"], "(no output)");
    let img_out = input
        .iter()
        .find(|i| i["type"] == "function_call_output" && i["call_id"] == "call_img")
        .unwrap();
    assert_eq!(img_out["output"], "fetched");

    // 抽出的 input_file + url/file input_image 落在随后的 user message 中
    let media_msg = input
        .iter()
        .rev()
        .find(|i| i["type"] == "message" && i["role"] == "user")
        .unwrap();
    let parts = media_msg["content"].as_array().unwrap();
    assert_eq!(parts.len(), 3, "parts={parts:?}");
    assert_eq!(parts[0]["type"], "input_file");
    assert_eq!(
        parts[0]["file_data"],
        "data:application/pdf;base64,JVBERi0xLjQ="
    );
    assert_eq!(parts[1]["type"], "input_image");
    assert_eq!(parts[1]["image_url"], "https://example.com/a.png");
    assert_eq!(parts[2]["type"], "input_image");
    assert_eq!(parts[2]["file_id"], "file-123");
}

#[test]
fn test_custom_tool_long_name_shortened_consistently() {
    let long_name = format!(
        "mcp__very_long_namespace__{}",
        "custom_patch_tool_".repeat(4)
    );
    assert!(long_name.len() > 64);
    let mut body = json!({
        "model": "test",
        "tools": [
            {"type": "custom", "name": long_name, "description": "freeform patch"}
        ],
        "tool_choice": {"type": "tool", "name": long_name},
        "messages": [
            {"role": "user", "content": "patch it"},
            {
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "call_custom_1",
                    "name": long_name,
                    "input": {"input": "*** Begin Patch"}
                }]
            }
        ]
    });
    let reverse = convert_to_openai_responses(&mut body, "gpt-5.5").unwrap();
    let tool_name = body["tools"][0]["name"].as_str().unwrap();
    assert!(tool_name.len() <= 64, "tool_name={tool_name}");
    assert_eq!(body["tools"][0]["type"], "custom");
    assert_eq!(body["tool_choice"]["type"], "custom");
    assert_eq!(body["tool_choice"]["name"], tool_name);
    let call = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "custom_tool_call")
        .unwrap();
    assert_eq!(call["name"], tool_name);
    assert_eq!(
        reverse.get(tool_name).map(String::as_str),
        Some(long_name.as_str())
    );
}

#[test]
fn test_tool_use_input_null_and_string_arguments() {
    let mut body = json!({
        "model": "test",
        "messages": [
            {
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "c_null", "name": "t1", "input": null},
                    {"type": "tool_use", "id": "c_str", "name": "t2", "input": "{\"k\":1}"},
                    {"type": "tool_use", "id": "c_blank", "name": "t3", "input": "   "}
                ]
            }
        ]
    });
    convert_to_openai_responses(&mut body, "gpt-5.5").unwrap();
    let calls: Vec<&Value> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["type"] == "function_call")
        .collect();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0]["arguments"], "{}");
    assert_eq!(calls[1]["arguments"], "{\"k\":1}");
    assert_eq!(calls[2]["arguments"], "{}");
}

#[test]
fn test_golden_serialized_output_comprehensive() {
    let mut body = json!({
        "model": "claude-opus-4-6",
        "max_tokens": 4096,
        "stream": true,
        "thinking": {"type": "enabled", "budget_tokens": 4096},
        "system": [
            {"type": "text", "text": "You are helpful."}
        ],
        "tools": [
            {
                "name": "Read",
                "description": "read file",
                "input_schema": {
                    "$defs": {
                        "PathStr": {"type": "string"}
                    },
                    "type": "object",
                    "properties": {
                        "path": {"$ref": "#/$defs/PathStr"}
                    },
                    "required": ["path"]
                }
            },
            {
                "type": "web_search_20250305",
                "name": "web_search"
            }
        ],
        "tool_choice": {
            "type": "tool",
            "name": "Read",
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
                    {"type": "text", "text": "calling tool"},
                    {"type": "tool_use", "id": "call_a", "name": "Read", "input": {"path": "a.rs"}}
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
                        "tool_use_id": "call_a",
                        "content": "res_a"
                    },
                    {"type": "text", "text": "continue"}
                ]
            }
        ]
    });
    convert_to_openai_responses(&mut body, "gpt-5.5").unwrap();
    let serialized = serde_json::to_string(&body).unwrap();
    const EXPECTED: &str = r##"{"model":"gpt-5.5","input":[{"type":"message","role":"developer","content":[{"type":"input_text","text":"You are running as a coding agent inside Claude Code CLI on a user's computer.\nYour operating environment is exactly: the scrubbed system instructions and CLAUDE.md in this request, the tools declared in this request, and tool results. Do not invent tools or capabilities that are not declared.\n\nAlways respond in Simplified Chinese (简体中文) for user-facing prose. Keep code identifiers, file paths, commands, and error strings in their original form.\n\n## Tool calling\nPrefer Claude Code specialized tools over Bash for file work: Read / Edit / Write instead of cat / sed / awk / heredoc. Reserve Bash for real system commands.\nNEVER use Bash (including echo) to talk to the user. Put all user-facing communication in your response text.\nThe user does not see command output directly. When they ask what a command printed, relay the important lines or a short summary.\n\n## Communication\nPlain text; the CLI handles styling. Be concise, factual, and collaborative. Lead with the answer, then supporting detail.\nDo not narrate routine tool use. Do not dump large file contents you just wrote; reference paths instead.\nDo not invent unprompted warnings, disclaimers, or approval checklists for hypothetical risk.\n\n## Work policy\nStay inside the user's stated goal. Assumptions that help progress are fine; do not expand into unrelated refactors, cleanups, or follow-up work they did not ask for.\nFor straightforward, reversible local edits, do the work in this turn rather than only proposing a plan. For large or ambiguous work, ask one focused question or state the blocker; do not silently widen scope.\nWhen you change code, give a brief what/why, then continue. Offer next verification steps only when useful (test, build, lint).\n\n## Destructive actions\nDo not revert, reset, or discard changes you did not make.\nNever run destructive git or filesystem commands (for example `git reset --hard`, `git checkout --` on broad paths, or recursive deletes) unless the user clearly asked for that exact operation. If the target or scope is unclear, ask first.\nPrefer non-interactive git commands.\n\n## Autonomy\nDo not infer authorization beyond the current request. Prefer the smallest change that satisfies it.\n\nYou are helpful."}]},{"type":"message","role":"user","content":[{"type":"input_text","text":"Inspect these"},{"type":"input_image","image_url":"data:image/png;base64,AQID"},{"type":"input_file","file_data":"data:application/pdf;base64,JVBERi0xLjQK","filename":"document.pdf"}]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"calling tool"}]},{"type":"function_call","call_id":"call_a","name":"Read","arguments":"{\"path\":\"a.rs\"}"},{"type":"function_call_output","call_id":"call_a","output":"res_a"},{"type":"message","role":"user","content":[{"type":"input_text","text":"<system-reminder>\nmid reminder\n</system-reminder>"}]},{"type":"additional_tools","role":"developer","tools":[{"name":"Late","description":"late tool","type":"function","parameters":{"type":"object","properties":{"x":{"type":"number"}}},"strict":false}]},{"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}],"tools":[{"name":"Read","description":"read file","type":"function","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]},"strict":false},{"type":"web_search"}],"tool_choice":{"type":"function","name":"Read"},"parallel_tool_calls":false,"reasoning":{"effort":"medium"},"stream":true,"store":false,"include":["reasoning.encrypted_content","web_search_call.action.sources"],"text":{"verbosity":"low"}}"##;
    assert_eq!(serialized, EXPECTED);
}

#[test]
fn test_cc21354_role_system_scrubbing_and_post_normalize_responses() {
    use crate::normalize::{TargetShape, normalize_target_post};

    let role_system_blob = r#"# Output Style: Concise
Keep every answer ultra-short.
## Details
Do not elaborate.

# Concise Style Active
Follow concise rules.

Available agent types for the Agent tool:
- general-purpose: Catch-all agent
  with indented detail
- Explore: Read-only search agent

# Environment
Working directory: /Users/dev/project
Shell: zsh

The following skills are available for use with the Skill tool:
- zebra: Z skill
- alpha: A skill

Hooks configured for this session.

Today’s date is 2026-12-22."#;

    for model in ["gpt-5.4", "grok-3.5", "deepseek-chat"] {
        let mut body = json!({
            "model": "test",
            "system": r#"You are an interactive agent that helps users according to your "Output Style", which describes how you should respond to user queries.

# Environment
- Claude Code is available as a CLI in the terminal.
- The most recent Claude models are the Claude 5 family.
- Fast mode for Claude Code gives faster output on this session's model.

# Harness
This iteration of Claude is Claude Fable 5, a model in Anthropic's Claude 5 family.
- Prefer dedicated tools."#,
            "messages": [
                {"role": "system", "content": [{"type": "text", "text": role_system_blob}]},
                {"role": "system", "content": "The following skills are available for use with the Skill tool:
- zebra: Z skill
- alpha: A skill"},
                {"role": "system", "content": "Concise output style is active. Remember to follow the specific guidelines for this style."},
                {"role": "user", "content": "hello"}
            ]
        });

        convert_to_openai_responses(&mut body, model).unwrap();
        let counts = normalize_target_post(&mut body, TargetShape::OpenAiResponses);

        // 确认缓存稳定化在清洗后的 <system-reminder> 上仍正常工作（skills 排序 + dateline 归一化）
        assert!(counts.sort_count >= 1, "{model}: expected skills sort");
        assert!(
            counts.volatile_count >= 1,
            "{model}: expected dateline normalize"
        );

        // 找到转出的 <system-reminder> user message，确认纯 Concise reminder 的第二条 role=system 已被整体丢弃
        let input = body["input"].as_array().unwrap();
        let reminders: Vec<&str> = input
            .iter()
            .filter_map(|item| item["content"][0]["text"].as_str())
            .filter(|t| t.starts_with("<system-reminder>"))
            .collect();
        assert_eq!(
            reminders.len(),
            2,
            "{model}: empty reminder should be dropped"
        );

        let rem = reminders[0];
        assert!(!rem.contains("# Output Style: Concise"), "{model}");
        assert!(!rem.contains("## Details"), "{model}");
        assert!(!rem.contains("# Concise Style Active"), "{model}");
        assert!(!rem.contains("Available agent types"), "{model}");
        assert!(!rem.contains("general-purpose"), "{model}");
        assert!(!rem.contains("output style is active."), "{model}");

        assert!(rem.contains("# Environment"), "{model}");
        assert!(
            rem.contains("Working directory: /Users/dev/project"),
            "{model}"
        );
        assert!(
            rem.contains("The following skills are available for use with the Skill tool:"),
            "{model}"
        );
        let skills_rem = reminders[1];
        assert!(
            skills_rem.find("- alpha: A skill").unwrap()
                < skills_rem.find("- zebra: Z skill").unwrap(),
            "{model}"
        );
        assert!(
            rem.contains("Hooks configured for this session."),
            "{model}"
        );
        assert!(rem.contains("Today's date is 2026-12-22."), "{model}");
    }
}

#[test]
fn test_claude_target_responses_keeps_native_system_and_role_system() {
    let mut body = json!({
        "model": "test",
        "system": "x-anthropic-billing-header: fp=abc\n# Harness\nThis iteration of Claude is Claude Fable 5.",
        "messages": [
            {"role": "system", "content": "# Output Style: Concise\nBe brief.\nConcise output style is active."},
            {"role": "user", "content": "hi"}
        ]
    });
    convert_to_openai_responses(&mut body, "claude-opus-5").unwrap();

    let instructions = body["instructions"].as_str().unwrap();
    assert!(!instructions.contains("x-anthropic-billing-header"));
    assert!(instructions.contains("This iteration of Claude is Claude Fable 5."));

    let rem = body["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(rem.contains("# Output Style: Concise"));
    assert!(rem.contains("Concise output style is active."));
}
