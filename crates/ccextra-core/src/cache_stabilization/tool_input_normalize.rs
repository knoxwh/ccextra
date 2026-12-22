//! PR-E11:将 `tool_use.input` 的键顺序归一化,以匹配工具 schema。
//!
//! 历史的 assistant `tool_use.input` 对象在跨轮次时键顺序不稳定,
//! 导致 cache prefix 出现字节漂移。在转换路径上,`input.Raw` 会被
//! 原样嵌入到 OpenAI 的 `arguments` 字符串中,因此该漂移会直接流向上游。
//!
//! 本模块对每个 `tool_use.input` 重新排序,使 schema 声明的键按 schema
//! `properties` 的顺序排在前面,其后是任何 schema 之外的键,按字典序排列。
//! 与 cache-fix 的 `tool-input-normalize`(它会 *丢弃* schema 之外的键——
//! 有损)不同,本模块保留它们:重排是为了稳定性,丢键是不可接受的。
//!
//! # 性质
//! - 幂等:已排序的 input 保持原样,返回 0。
//! - 无损:不丢弃任何键;仅改变顺序。
//! - 仅针对 Anthropic 形态;只在转换前的 Anthropic body 上调用。

use serde_json::{Map, Value};
use std::collections::HashMap;

/// 将 `tool_use.input` 的键顺序归一化,以匹配每个工具的 schema。
/// 返回被重建的 `tool_use` 块数。
pub fn normalize_tool_use_inputs(body: &mut Value) -> usize {
    normalize_anthropic(body)
}

/// 零分配判断 `input` 是否已按目标顺序排列：
/// 前段为 `input` 中存在的 schema 键（按 `schema_keys` 顺序），
/// 后段为其余 schema 之外的键（按字典序）。
fn is_input_in_desired_order(input: &Map<String, Value>, schema_keys: &[String]) -> bool {
    let mut iter = input.keys().map(String::as_str);
    for sk in schema_keys {
        if input.contains_key(sk.as_str()) && iter.next() != Some(sk.as_str()) {
            return false;
        }
    }
    // 剩余未消费的键恰好是所有 schema 之外的键，验证是否已按字典序递增。
    let mut prev: Option<&str> = None;
    for ext in iter {
        if prev.is_some_and(|p| p > ext) {
            return false;
        }
        prev = Some(ext);
    }
    true
}

fn normalize_anthropic(body: &mut Value) -> usize {
    // 构建 tool_name -> schema 属性键顺序的映射（同名工具保持后者覆盖）。
    let mut schemas: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(Value::Array(tools)) = body.get("tools") {
        for tool in tools {
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            if let Some(Value::Object(props)) = tool.pointer("/input_schema/properties") {
                schemas.insert(name.to_string(), props.keys().cloned().collect());
            }
        }
    }
    if schemas.is_empty() {
        return 0;
    }

    let Some(Value::Array(messages)) = body.get_mut("messages") else {
        return 0;
    };
    let mut count = 0;

    for msg in messages.iter_mut() {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(Value::Array(content)) = msg.get_mut("content") else {
            continue;
        };
        for block in content.iter_mut() {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let Some(schema_keys) = block
                .get("name")
                .and_then(Value::as_str)
                .and_then(|name| schemas.get(name))
            else {
                continue;
            };
            let Some(Value::Object(input)) = block.get_mut("input") else {
                continue;
            };

            if is_input_in_desired_order(input, schema_keys) {
                continue;
            }

            // 零值克隆重排：移出原 map，按目标顺序逐项 move 进新 map。
            let mut old = std::mem::take(input);
            let mut rebuilt = Map::with_capacity(old.len());
            for sk in schema_keys {
                if let Some((k, v)) = old.remove_entry(sk.as_str()) {
                    rebuilt.insert(k, v);
                }
            }
            if !old.is_empty() {
                let mut external: Vec<(String, Value)> = old.into_iter().collect();
                external.sort_by(|a, b| a.0.cmp(&b.0));
                for (k, v) in external {
                    rebuilt.insert(k, v);
                }
            }
            *input = rebuilt;
            count += 1;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tools() -> Value {
        json!([{
            "name": "edit_file",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"}
                }
            }
        }])
    }

    fn keys(input: &Value) -> Vec<String> {
        input.as_object().unwrap().keys().cloned().collect()
    }

    #[test]
    fn reorders_input_to_schema_order() {
        // input 以 content-then-path 到达;schema 声明 path-then-content
        let mut body = json!({
            "tools": tools(),
            "messages": [{
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "t1",
                    "name": "edit_file",
                    "input": {"content": "hello", "path": "/a"}
                }]
            }]
        });
        let count = normalize_tool_use_inputs(&mut body);
        assert_eq!(count, 1);
        let input = &body["messages"][0]["content"][0]["input"];
        assert_eq!(keys(input), vec!["path", "content"]);
        assert_eq!(input["path"], "/a");
        assert_eq!(input["content"], "hello");
    }

    #[test]
    fn preserves_schema_external_keys_sorted_after() {
        // input 有 schema 之外的额外键——保留,按字典序排序,排在 schema 键之后
        let mut body = json!({
            "tools": tools(),
            "messages": [{
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "t1",
                    "name": "edit_file",
                    "input": {"zeta": 1, "content": "c", "alpha": 2, "path": "/p"}
                }]
            }]
        });
        let count = normalize_tool_use_inputs(&mut body);
        assert_eq!(count, 1);
        let input = &body["messages"][0]["content"][0]["input"];
        assert_eq!(keys(input), vec!["path", "content", "alpha", "zeta"]);
        assert_eq!(input["zeta"], 1);
        assert_eq!(input["alpha"], 2);
    }

    #[test]
    fn already_ordered_input_is_noop() {
        let original = json!({
            "tools": tools(),
            "messages": [{
                "role": "assistant",
                "content": [{
                    "type": "tool_use", "id": "t1", "name": "edit_file",
                    "input": {"path": "/p", "content": "c"}
                }]
            }]
        });
        let mut body = original.clone();
        let count = normalize_tool_use_inputs(&mut body);
        assert_eq!(count, 0);
        assert_eq!(body, original);
    }

    #[test]
    fn idempotent() {
        let mut body = json!({
            "tools": tools(),
            "messages": [{
                "role": "assistant",
                "content": [{
                    "type": "tool_use", "id": "t1", "name": "edit_file",
                    "input": {"content": "c", "path": "/p"}
                }]
            }]
        });
        let c1 = normalize_tool_use_inputs(&mut body);
        assert_eq!(c1, 1);
        let snapshot = body.clone();
        let c2 = normalize_tool_use_inputs(&mut body);
        assert_eq!(c2, 0);
        assert_eq!(body, snapshot);
    }

    #[test]
    fn cross_turn_stable() {
        // 相同的 input,不同的键顺序——归一化后完全相同。
        let mk = |input: Value| {
            json!({
                "tools": tools(),
                "messages": [{
                    "role": "assistant",
                    "content": [{"type": "tool_use", "id": "t1", "name": "edit_file", "input": input}]
                }]
            })
        };
        let mut a = mk(json!({"content": "c", "path": "/p"}));
        let mut b = mk(json!({"path": "/p", "content": "c"}));
        normalize_tool_use_inputs(&mut a);
        normalize_tool_use_inputs(&mut b);
        assert_eq!(a, b);
    }

    #[test]
    fn no_tools_or_no_messages_returns_zero() {
        let mut no_tools = json!({"messages": [{"role": "assistant", "content": []}]});
        assert_eq!(normalize_tool_use_inputs(&mut no_tools), 0);
        let mut no_msgs = json!({"tools": tools()});
        assert_eq!(normalize_tool_use_inputs(&mut no_msgs), 0);
    }

    #[test]
    fn unknown_tool_name_skipped() {
        let original = json!({
            "tools": tools(),
            "messages": [{
                "role": "assistant",
                "content": [{
                    "type": "tool_use", "id": "t1", "name": "other_tool",
                    "input": {"z": 1, "a": 2}
                }]
            }]
        });
        let mut body = original.clone();
        let count = normalize_tool_use_inputs(&mut body);
        assert_eq!(count, 0);
        assert_eq!(body, original);
    }

    #[test]
    fn skips_non_object_input() {
        // tool_use.input 是字符串而非对象——必须被安全跳过。
        let original = json!({
            "tools": tools(),
            "messages": [{
                "role": "assistant",
                "content": [{
                    "type": "tool_use", "id": "t1", "name": "edit_file",
                    "input": "not-an-object"
                }]
            }]
        });
        let mut body = original.clone();
        assert_eq!(normalize_tool_use_inputs(&mut body), 0);
        assert_eq!(body, original);
    }

    #[test]
    fn skips_tool_with_missing_properties() {
        // 工具声明了 input_schema 但没有 properties——不在 schemas 映射中,
        // 因此其 tool_use 块被跳过。
        let mut body = json!({
            "tools": [{
                "name": "no_props",
                "input_schema": {"type": "object"}
            }],
            "messages": [{
                "role": "assistant",
                "content": [{
                    "type": "tool_use", "id": "t1", "name": "no_props",
                    "input": {"zeta": 1, "alpha": 2}
                }]
            }]
        });
        let original = body.clone();
        assert_eq!(normalize_tool_use_inputs(&mut body), 0);
        assert_eq!(body, original);
    }

    #[test]
    fn reorders_complex_values_and_handles_ordered_extra_keys() {
        // 含缺失 schema 键、多个额外键乱序、嵌套对象/数组，以及已有序的含额外键场景
        let mut body = json!({
            "tools": tools(),
            "messages": [{
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "t1",
                        "name": "edit_file",
                        "input": {
                            "z_extra": [1, 2, {"nested": true}],
                            "content": "hello",
                            "a_extra": {"k": "v"}
                        }
                    },
                    {
                        "type": "tool_use",
                        "id": "t2",
                        "name": "edit_file",
                        "input": {
                            "path": "/a",
                            "a_extra": 1,
                            "z_extra": 2
                        }
                    },
                    {
                        "type": "tool_use",
                        "id": "t3",
                        "name": "edit_file",
                        "input": {}
                    }
                ]
            }]
        });

        let count = normalize_tool_use_inputs(&mut body);
        assert_eq!(
            count, 1,
            "only t1 should be reordered; t2 and t3 already ordered"
        );
        assert_eq!(
            keys(&body["messages"][0]["content"][0]["input"]),
            vec!["content", "a_extra", "z_extra"]
        );
        assert_eq!(
            body["messages"][0]["content"][0]["input"]["z_extra"],
            json!([1, 2, {"nested": true}])
        );
        assert_eq!(
            keys(&body["messages"][0]["content"][1]["input"]),
            vec!["path", "a_extra", "z_extra"]
        );
        assert_eq!(normalize_tool_use_inputs(&mut body), 0);
    }
}
