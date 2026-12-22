//! PR-E1：工具数组确定性排序 + PR-E2：schema 键排序。
//!
//! 本模块为 Anthropic 和 OpenAI 两种工具形态提供 Phase E 归一化。
//! 当任一工具带有显式 `cache_control` 标记时，跳过归一化。

use std::borrow::Cow;
use std::cmp::Ordering;

use serde_json::Value;
use sha2::{Digest, Sha256};

/// 为可观测性记录的 Phase E 归一化标志。
#[derive(Debug, Clone, Copy, Default)]
pub struct NormalizationApplied {
    pub e1_tool_sort: bool,
    pub e2_schema_sort: bool,
}

/// 按名称确定性地对 `tools[]` 排序（原地操作）。
///
/// 排序键：`tool["name"]` 作为字符串。对于缺少名称的工具（罕见；API
/// 要求必须有名称，但畸形输入确实会到达代理），回退键为工具对象
/// canonical-JSON 序列化的 SHA-256 十六进制摘要。该值不透明，
/// 仅用于进程内排序，从不持久化，也从不跨主机比较。
///
/// 若排序改变了顺序则返回 `true`，若数组已有序则返回 `false`
/// （幂等信号）。调用方使用该信号发出结构化事件，使仪表盘可以看到
/// 该策略触发的频率。
///
/// # 稳定性
///
/// 使用稳定排序（`sort_by_cached_key`）：相同键保留原始顺序。两个恰好发生
/// SHA-256 碰撞的无名工具将保持其原始相对顺序 —— 对任何实际输入而言
/// 碰撞都极其罕见，但该契约仍然成立。
///
/// 切片签名（`&mut [Value]`）优于 `&mut Vec<Value>`，符合 clippy
/// 的 `ptr_arg` 建议：调用方可传入 `Vec` 或任意 `&mut [Value]`，
/// 且我们不需要 `Vec` 特有的操作。
pub fn sort_tools_deterministically(tools: &mut [Value]) -> bool {
    if tools.len() < 2 {
        return false;
    }
    // 借用预检：有名工具直接比较 &str，已有序时零分配返回 false。
    if tools
        .windows(2)
        .all(|pair| sort_key_cow(&pair[0]) <= sort_key_cow(&pair[1]))
    {
        return false;
    }
    // 每个工具仅计算一次排序键，避免比较期重复分配 String。
    tools.sort_by_cached_key(sort_key);
    true
}

fn tool_name_ref(tool: &Value) -> Option<&str> {
    tool.get("name").and_then(Value::as_str).or_else(|| {
        tool.get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
    })
}

fn hex_encode_sha256(digest: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(digest.len() * 2);
    for &b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn unnamed_tool_hash(tool: &Value) -> String {
    // 无名工具的回退：canonical-JSON 序列化的 SHA-256。对于给定的 `Value`，
    // `serde_json::to_vec` 是确定性的，因为 `preserve_order` 工作区特性
    // 将对象键顺序固定为插入顺序。
    let serialized = serde_json::to_vec(tool).unwrap_or_default();
    let digest = Sha256::digest(&serialized);
    hex_encode_sha256(&digest)
}

fn sort_key_cow(tool: &Value) -> Cow<'_, str> {
    if let Some(name) = tool_name_ref(tool) {
        return Cow::Borrowed(name);
    }
    Cow::Owned(unnamed_tool_hash(tool))
}

/// 为工具构建确定性排序键。仅在本模块内公开；公开 API 是
/// [`sort_tools_deterministically`]。
///
/// 在两个已知位置查找名称：
///
///   1. `tool["name"]` —— Anthropic 形态（`{"name": "...",
///      "input_schema": ...}`）。
///   2. `tool["function"]["name"]` —— OpenAI Chat Completions 形态
///      （`{"type": "function", "function": {"name": "...",
///      "parameters": ...}}`）。
///
/// 两家提供方都恰好把工具名称放在其中一个位置；两者都不匹配的工具
/// 是罕见的畸形输入，会回退到 SHA-256-of-canonical-JSON 回退方案。
fn sort_key(tool: &Value) -> String {
    if let Some(name) = tool_name_ref(tool) {
        return name.to_string();
    }
    unnamed_tool_hash(tool)
}

/// 若任一工具对象在其顶层带有 `cache_control` 字段，则返回 `true`。
///
/// Anthropic API 把 `cache_control` 放在工具对象本身
/// （例如 `{"name": "x", "cache_control": {"type": "ephemeral"}, ...}`）。
/// 客户用它标记一个依赖工具在数组中*位置*的缓存断点 —— 对工具重新排序
/// 会改变标记"之前"的内容，从而悄然改变缓存范围，违背客户意图。
/// 因此当任一工具带有该标记时，我们跳过排序。
///
/// 此函数只检查顶层字段。嵌套在 `input_schema` 内的标记（任何公开 API
/// 都不会在那里放置）不会被捕获 —— 但它们也不依赖位置，因此安全契约
/// 仍然成立。
pub fn any_tool_has_cache_control(tools: &[Value]) -> bool {
    tools.iter().any(|tool| tool.get("cache_control").is_some())
}

/// 递归地对 `value` 中每个 JSON 对象节点的键进行排序（原地操作）。
/// PR-E2。
///
/// JSON Schema 允许任意键序，但缓存命中要求字节完全一致。不同 SDK
/// 序列化器以不同顺序发出键（有些排序，有些保留插入顺序，有些是
/// 哈希随机化的）。此遍历器将每个 `Value::Object` 重写为字母顺序的键，
/// 使相同的逻辑 schema 无论上游序列化器行为如何都序列化成相同的字节。
///
/// # 数组语义
///
/// JSON Schema 数组是有序的。`oneOf`、`anyOf`、`allOf`、`prefixItems`
/// 和 `enum` 的元素顺序都带有语义含义 —— 因此该遍历器逐元素递归
/// 进入数组，但不会对数组本身重新排序。（对 `oneOf` 重新排序在语义上
/// 是无操作，但仍会改变字节；我们保留客户顺序以尊重其意图。）
///
/// # 幂等性
///
/// 对已排序的 map 再次排序会得到字节一致的输出：我们重建一个按字母
/// 顺序填充的全新 `serde_json::Map`，而 `Map`（配合工作区 `preserve_order`
/// 特性）按插入顺序发出键。因此第二遍会生成相同的 `Map` 字面量。
///
/// # 标记安全
///
/// 与 PR-E1 不同，此函数没有 `cache_control` 标记检查。Anthropic API
/// 把 `cache_control` 放在工具*对象*本身
/// （`{"name": ..., "cache_control": {...}, "input_schema": {...}}`），
/// 而不是放在 `input_schema` 内部。对 `input_schema` 内的键排序不会移动
/// 标记，因此无论哪种情况，客户的缓存断点意图都得到保留。调用方因此
/// 可以自由地为任何工具传入 schema，无论其是否带有标记。
pub fn sort_schema_keys_recursive(value: &mut Value) {
    // serde_json 1.0.151+ 的 `sort_all_objects` 语义等价(对象键按 `str`
    // 序排序、数组顺序保留、递归进两者),且原地 `sort_keys` 无逐层克隆,
    // 实测比手写递归重建快约 5x。preserve_order 为 workspace 级 feature。
    value.sort_all_objects();
}

/// OpenAI Chat Completions 工具定义的 Phase E 归一化。
///
/// 仅 PAYG：确定性地排序 `tools[]`（PR-E1），并递归排序
/// `function.parameters` 的 schema 键（PR-E2）。当任一工具带有
/// `cache_control` 标记时跳过 E1 工具排序（Anthropic 标记由代理放置；
/// OpenAI 没有原生等价物）；E2 schema 键排序无论标记与否都无条件运行。
///
/// 返回 `NormalizationApplied` 标志以供可观测性使用。
pub fn normalize_tool_definitions_openai_chat(body: &mut Value) -> NormalizationApplied {
    let mut applied = NormalizationApplied::default();

    if let Some(tools) = body.get_mut("tools").and_then(|t| t.as_array_mut()) {
        // E1：按名称排序工具（若任一工具有 cache_control 则跳过）。
        if !any_tool_has_cache_control(tools) {
            let changed = sort_tools_deterministically(tools);
            if changed {
                tracing::debug!("OpenAI tools sorted deterministically (E1)");
            }
            applied.e1_tool_sort = changed;
        }
    }
    // E2：在 function.parameters 上递归排序 schema 键。
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools.iter_mut() {
            if let Some(schema) = tool
                .get_mut("function")
                .and_then(|f| f.get_mut("parameters"))
            {
                sort_schema_keys_recursive(schema);
                applied.e2_schema_sort = true;
            }
        }
    }

    applied
}

/// OpenAI Responses 工具定义的 Phase E 归一化。
///
/// 同时支持直接 Responses 工具（`tools[].{name,parameters}`）和
/// Chat 兼容的 function 工具（`tools[].function.{name,parameters}`）。
pub fn normalize_tool_definitions_responses(body: &mut Value) -> NormalizationApplied {
    let mut applied = NormalizationApplied::default();

    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools.iter_mut() {
            if sort_responses_tool_schema_keys(tool) {
                applied.e2_schema_sort = true;
            }
        }

        // 注意:重复 (type, name) 组内的 responses_tool_schema_hash 依赖上方
        // sort_responses_tool_schema_keys 已将各工具 schema 原地排序,调用顺序不可颠倒。
        if !any_tool_has_cache_control(tools) {
            let changed = sort_responses_tools_deterministically(tools);
            if changed {
                tracing::debug!("OpenAI Responses tools sorted deterministically (E1)");
            }
            applied.e1_tool_sort = changed;
        }
    }

    applied
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ResponsesPrimaryKeyRef<'a> {
    Named(&'a str, &'a str),
    Unnamed(String),
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ResponsesPrimaryKeyOwned {
    Named(String, String),
    Unnamed(String),
}

fn responses_tool_type_and_name(tool: &Value) -> (&str, &str) {
    let tool_type = tool.get("type").and_then(Value::as_str).unwrap_or("");
    let name = tool_name_ref(tool).unwrap_or("");
    (tool_type, name)
}

fn responses_primary_key_ref(tool: &Value) -> ResponsesPrimaryKeyRef<'_> {
    let (tool_type, name) = responses_tool_type_and_name(tool);
    if !tool_type.is_empty() || !name.is_empty() {
        ResponsesPrimaryKeyRef::Named(tool_type, name)
    } else {
        ResponsesPrimaryKeyRef::Unnamed(sort_key(tool))
    }
}

fn responses_primary_key_owned(tool: &Value) -> ResponsesPrimaryKeyOwned {
    let (tool_type, name) = responses_tool_type_and_name(tool);
    if !tool_type.is_empty() || !name.is_empty() {
        ResponsesPrimaryKeyOwned::Named(tool_type.to_string(), name.to_string())
    } else {
        ResponsesPrimaryKeyOwned::Unnamed(sort_key(tool))
    }
}

/// 按 `(type, name)` 主序排序 Responses 工具；仅对 `(type, name)` 重复的连续组
/// 计算 schema SHA-256 做确定性 tie-break，工具名唯一时零 SHA-256 开销。
fn sort_responses_tools_deterministically(tools: &mut [Value]) -> bool {
    if tools.len() < 2 {
        return false;
    }

    let mut primary_sorted = true;
    let mut has_adjacent_tie = false;
    for pair in tools.windows(2) {
        match responses_primary_key_ref(&pair[0]).cmp(&responses_primary_key_ref(&pair[1])) {
            Ordering::Less => {}
            Ordering::Equal => has_adjacent_tie = true,
            Ordering::Greater => {
                primary_sorted = false;
                break;
            }
        }
    }

    if primary_sorted && !has_adjacent_tie {
        return false;
    }

    let mut changed = !primary_sorted;
    if !primary_sorted {
        tools.sort_by_cached_key(responses_primary_key_owned);
    }

    // 仅对 (type, name) 相同的连续组计算 schema SHA-256 做 tie-break。
    let mut i = 0;
    while i < tools.len() {
        let mut j = i + 1;
        let key_i = responses_tool_type_and_name(&tools[i]);
        if !key_i.0.is_empty() || !key_i.1.is_empty() {
            while j < tools.len() && responses_tool_type_and_name(&tools[j]) == key_i {
                j += 1;
            }
            if j - i >= 2 && sort_responses_tie_group(&mut tools[i..j]) {
                changed = true;
            }
        }
        i = j;
    }

    changed
}

fn sort_responses_tie_group(group: &mut [Value]) -> bool {
    let hashes: Vec<String> = group.iter().map(responses_tool_schema_hash).collect();
    if hashes.windows(2).all(|pair| pair[0] <= pair[1]) {
        return false;
    }
    let mut keyed: Vec<(String, Value)> = hashes
        .into_iter()
        .zip(group.iter_mut().map(std::mem::take))
        .collect();
    // 稳定排序：相同 schema hash 保留原始相对顺序。
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    for (slot, (_, val)) in group.iter_mut().zip(keyed) {
        *slot = val;
    }
    true
}

fn sort_responses_tool_schema_keys(tool: &mut Value) -> bool {
    let mut applied = false;
    for path in ["parameters", "input_schema"] {
        if let Some(schema) = tool.get_mut(path) {
            sort_schema_keys_recursive(schema);
            applied = true;
        }
    }
    if let Some(schema) = tool
        .get_mut("function")
        .and_then(|f| f.get_mut("parameters"))
    {
        sort_schema_keys_recursive(schema);
        applied = true;
    }
    applied
}

fn responses_tool_schema_hash(tool: &Value) -> String {
    let schema = tool
        .get("parameters")
        .or_else(|| tool.get("input_schema"))
        .or_else(|| tool.get("function").and_then(|f| f.get("parameters")));
    let Some(schema) = schema else {
        return String::new();
    };
    // schema 已由 sort_responses_tool_schema_keys 原地排序,直接序列化
    let digest = Sha256::digest(serde_json::to_vec(schema).unwrap_or_default());
    hex_encode_sha256(&digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ─── E1：sort_tools_deterministically ─────────────────────────

    #[test]
    fn sort_alphabetic_by_name() {
        let mut tools = vec![
            json!({"name": "B"}),
            json!({"name": "A"}),
            json!({"name": "C"}),
        ];
        let changed = sort_tools_deterministically(&mut tools);
        assert!(changed, "out-of-order input should report a reorder");
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t.get("name").and_then(Value::as_str).unwrap())
            .collect();
        assert_eq!(names, vec!["A", "B", "C"]);
    }

    #[test]
    fn idempotent_resort_no_change() {
        let mut tools = vec![
            json!({"name": "A"}),
            json!({"name": "B"}),
            json!({"name": "C"}),
        ];
        let changed = sort_tools_deterministically(&mut tools);
        assert!(!changed, "already-sorted input must report no reorder");
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t.get("name").and_then(Value::as_str).unwrap())
            .collect();
        assert_eq!(names, vec!["A", "B", "C"]);
    }

    #[test]
    fn byte_stable_across_runs() {
        // 两个独立打乱的输入在排序后产生字节一致的序列化输出。
        // 这是核心不变量：无论上游客户端工具收集顺序如何，
        // 上游看到的都是相同的字节。
        let mut input_a = vec![
            json!({"name": "search", "description": "x"}),
            json!({"name": "fetch", "description": "y"}),
            json!({"name": "edit", "description": "z"}),
        ];
        let mut input_b = vec![
            json!({"name": "edit", "description": "z"}),
            json!({"name": "search", "description": "x"}),
            json!({"name": "fetch", "description": "y"}),
        ];
        sort_tools_deterministically(&mut input_a);
        sort_tools_deterministically(&mut input_b);
        let a_bytes = serde_json::to_vec(&input_a).unwrap();
        let b_bytes = serde_json::to_vec(&input_b).unwrap();
        assert_eq!(
            a_bytes, b_bytes,
            "different inputs with same tool set must serialize identically after sort"
        );
    }

    #[test]
    fn sort_alphabetic_by_openai_function_name() {
        // OpenAI Chat 形态：名称位于 `tool.function.name`。
        let mut tools = vec![
            json!({"type": "function", "function": {"name": "Z_tool"}}),
            json!({"type": "function", "function": {"name": "A_tool"}}),
            json!({"type": "function", "function": {"name": "M_tool"}}),
        ];
        let changed = sort_tools_deterministically(&mut tools);
        assert!(changed);
        let names: Vec<&str> = tools
            .iter()
            .map(|t| {
                t.get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .unwrap()
            })
            .collect();
        assert_eq!(names, vec!["A_tool", "M_tool", "Z_tool"]);
    }

    #[test]
    fn unnamed_tool_uses_sha256_fallback() {
        // 两个无名工具 —— canonical JSON 的 SHA-256 确定性地打破平局。
        // 序列化输出必须跨运行稳定。
        let mut tools = vec![
            json!({"description": "second"}),
            json!({"description": "first"}),
        ];
        let _ = sort_tools_deterministically(&mut tools);
        let bytes_run1 = serde_json::to_vec(&tools).unwrap();

        let mut tools2 = vec![
            json!({"description": "first"}),
            json!({"description": "second"}),
        ];
        let _ = sort_tools_deterministically(&mut tools2);
        let bytes_run2 = serde_json::to_vec(&tools2).unwrap();

        assert_eq!(
            bytes_run1, bytes_run2,
            "unnamed-tool SHA-256 fallback must produce stable byte output"
        );
    }

    #[test]
    fn cache_control_detection_finds_marker() {
        let with_marker = vec![
            json!({"name": "A"}),
            json!({"name": "B", "cache_control": {"type": "ephemeral"}}),
            json!({"name": "C"}),
        ];
        assert!(any_tool_has_cache_control(&with_marker));

        let without_marker = vec![
            json!({"name": "A"}),
            json!({"name": "B"}),
            json!({"name": "C"}),
        ];
        assert!(!any_tool_has_cache_control(&without_marker));
    }

    #[test]
    fn cache_control_detection_returns_false_on_empty_tools() {
        let empty: Vec<Value> = Vec::new();
        assert!(!any_tool_has_cache_control(&empty));
    }

    // proptest 性能测试已删除(dev-dependencies 限制)
    // 核心不变量已被上面的确定性测试覆盖

    // ─── E2：sort_schema_keys_recursive ───────────────────────────

    #[test]
    fn sorts_top_level_object_keys() {
        let mut value = json!({
            "type": "object",
            "properties": {},
            "required": [],
        });
        sort_schema_keys_recursive(&mut value);
        let serialized = serde_json::to_string(&value).unwrap();
        let p_pos = serialized.find("\"properties\"").unwrap();
        let r_pos = serialized.find("\"required\"").unwrap();
        let t_pos = serialized.find("\"type\"").unwrap();
        assert!(
            p_pos < r_pos && r_pos < t_pos,
            "expected alphabetic order properties < required < type, got: {serialized}"
        );
    }

    #[test]
    fn sorts_nested_property_keys() {
        let mut value = json!({
            "type": "object",
            "properties": {
                "z_field": {"type": "string"},
                "a_field": {"type": "integer"},
                "m_field": {"type": "boolean"},
            },
        });
        sort_schema_keys_recursive(&mut value);
        let serialized = serde_json::to_string(&value).unwrap();
        let a_pos = serialized.find("\"a_field\"").unwrap();
        let m_pos = serialized.find("\"m_field\"").unwrap();
        let z_pos = serialized.find("\"z_field\"").unwrap();
        assert!(
            a_pos < m_pos && m_pos < z_pos,
            "nested property keys must be sorted alphabetically; got: {serialized}"
        );
    }

    #[test]
    fn preserves_array_order_in_oneof() {
        let mut value = json!({
            "oneOf": [
                {"const": "third"},
                {"const": "first"},
                {"const": "second"},
            ],
        });
        sort_schema_keys_recursive(&mut value);
        let arr = value.get("oneOf").and_then(Value::as_array).unwrap();
        let consts: Vec<&str> = arr
            .iter()
            .map(|v| v.get("const").and_then(Value::as_str).unwrap())
            .collect();
        assert_eq!(
            consts,
            vec!["third", "first", "second"],
            "JSON Schema arrays (oneOf) must preserve element order"
        );
    }

    #[test]
    fn idempotent_resort_schema() {
        let mut value = json!({
            "type": "object",
            "properties": {
                "z": {"type": "integer", "default": 1, "description": "z field"},
                "a": {"type": "string", "minLength": 1, "default": "x"},
            },
            "additionalProperties": false,
            "required": ["a", "z"],
        });
        sort_schema_keys_recursive(&mut value);
        let bytes_first = serde_json::to_vec(&value).unwrap();
        sort_schema_keys_recursive(&mut value);
        let bytes_second = serde_json::to_vec(&value).unwrap();
        assert_eq!(
            bytes_first, bytes_second,
            "second sort over already-sorted schema must be a byte-equal no-op"
        );
    }

    #[test]
    fn does_not_alter_arrays_within_arrays() {
        // 嵌套数组在每一层都保留顺序。
        let mut value = json!({
            "examples": [
                [3, 1, 2],
                ["c", "a", "b"],
            ],
        });
        sort_schema_keys_recursive(&mut value);
        let outer = value.get("examples").and_then(Value::as_array).unwrap();
        let inner_nums: Vec<i64> = outer[0]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_i64().unwrap())
            .collect();
        assert_eq!(inner_nums, vec![3, 1, 2]);
        let inner_strs: Vec<&str> = outer[1]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(inner_strs, vec!["c", "a", "b"]);
    }

    #[test]
    fn handles_deeply_nested_schemas() {
        let mut value = json!({
            "type": "object",
            "properties": {
                "outer": {
                    "type": "object",
                    "properties": {
                        "inner": {
                            "type": "object",
                            "properties": {
                                "z_deep": {"type": "string"},
                                "a_deep": {"type": "integer"},
                            },
                            "required": ["z_deep", "a_deep"],
                        },
                    },
                },
            },
        });
        sort_schema_keys_recursive(&mut value);
        let serialized = serde_json::to_string(&value).unwrap();
        let a_pos = serialized.find("\"a_deep\"").unwrap();
        let z_pos = serialized.find("\"z_deep\"").unwrap();
        assert!(
            a_pos < z_pos,
            "deeply-nested keys must be sorted alphabetically; got: {serialized}"
        );
    }

    #[test]
    fn normalize_responses_direct_tool_parameters_sorts_schema_keys() {
        let mut body_a = json!({
            "tools": [{
                "type": "function",
                "name": "search",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "b": {"type": "string"},
                        "a": {"type": "string"}
                    },
                    "required": ["b", "a"]
                }
            }],
            "input": "hello"
        });
        let mut body_b = json!({
            "tools": [{
                "type": "function",
                "name": "search",
                "parameters": {
                    "required": ["b", "a"],
                    "properties": {
                        "a": {"type": "string"},
                        "b": {"type": "string"}
                    },
                    "type": "object"
                }
            }],
            "input": "hello"
        });

        normalize_tool_definitions_responses(&mut body_a);
        normalize_tool_definitions_responses(&mut body_b);

        assert_eq!(
            serde_json::to_vec(&body_a).unwrap(),
            serde_json::to_vec(&body_b).unwrap()
        );
    }

    #[test]
    fn normalize_responses_direct_tools_sorts_duplicate_names_by_schema() {
        let mut body_a = json!({
            "tools": [
                {"type": "function", "name": "lookup", "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}},
                {"type": "function", "name": "lookup", "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}}
            ],
            "input": "hello"
        });
        let mut body_b = json!({
            "tools": [
                {"type": "function", "name": "lookup", "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}},
                {"type": "function", "name": "lookup", "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}}
            ],
            "input": "hello"
        });

        normalize_tool_definitions_responses(&mut body_a);
        normalize_tool_definitions_responses(&mut body_b);

        assert_eq!(
            serde_json::to_vec(&body_a).unwrap(),
            serde_json::to_vec(&body_b).unwrap()
        );
    }

    #[test]
    fn normalize_responses_cache_control_marker_skips_direct_tool_reorder() {
        let mut body = json!({
            "tools": [
                {"type": "function", "name": "z_tool", "parameters": {"type": "object"}},
                {"type": "function", "name": "a_tool", "cache_control": {"type": "ephemeral"}, "parameters": {"type": "object"}}
            ],
            "input": "hello"
        });

        let applied = normalize_tool_definitions_responses(&mut body);

        assert!(!applied.e1_tool_sort);
        assert_eq!(body["tools"][0]["name"].as_str(), Some("z_tool"));
        assert_eq!(body["tools"][1]["name"].as_str(), Some("a_tool"));
    }

    #[test]
    fn normalize_responses_multi_tie_missing_schema_and_changed_flag() {
        // 1. 唯一工具已有序：e1_tool_sort 必须为 false
        let mut sorted_unique = json!({
            "tools": [
                {"type": "custom", "name": "alpha"},
                {"type": "function", "name": "alpha", "parameters": {"type": "object"}},
                {"type": "function", "name": "beta", "parameters": {"type": "object"}}
            ]
        });
        let applied = normalize_tool_definitions_responses(&mut sorted_unique);
        assert!(
            !applied.e1_tool_sort,
            "already sorted unique tools should not report change"
        );

        // 2. 多重同名冲突（含无 schema、null schema、对象 schema）与全量旧键对照
        let legacy_key = |tool: &Value| -> String {
            let t = tool.get("type").and_then(Value::as_str).unwrap_or("");
            let n = tool_name_ref(tool).unwrap_or("");
            let h = responses_tool_schema_hash(tool);
            format!("{t}\x00{n}\x00{h}")
        };
        let mut body = json!({
            "tools": [
                {"type": "function", "name": "dup", "parameters": {"type": "object", "properties": {"z": {"type": "string"}}}},
                {"type": "function", "name": "dup", "parameters": null},
                {"type": "function", "name": "dup"},
                {"type": "function", "name": "dup", "parameters": {"type": "object", "properties": {"a": {"type": "string"}}}}
            ]
        });
        let mut expected = body.clone();
        for tool in expected["tools"].as_array_mut().unwrap() {
            sort_responses_tool_schema_keys(tool);
        }
        expected["tools"]
            .as_array_mut()
            .unwrap()
            .sort_by_cached_key(legacy_key);

        let applied_first = normalize_tool_definitions_responses(&mut body);
        assert!(
            applied_first.e1_tool_sort,
            "primary-sorted but tie-unsorted must report changed"
        );
        assert_eq!(
            serde_json::to_vec(&body).unwrap(),
            serde_json::to_vec(&expected).unwrap(),
            "tie-break order must match legacy full-hash key byte-for-byte"
        );

        // 二次调用幂等且 e1_tool_sort 为 false
        let applied_second = normalize_tool_definitions_responses(&mut body);
        assert!(!applied_second.e1_tool_sort, "second pass must be no-op");
    }
}
