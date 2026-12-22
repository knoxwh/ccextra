// 本地 JSON Schema `$ref` 内联展开(对齐 CLIProxyAPI internal/util/gemini_schema.go / c558d320 #6732)
//
// 供 Responses 工具 schema 归一化使用;跳过 literal 关键字
// (`default`/`example`/`examples`/`const`/`enum`) 内的伪 schema 键,
// 并对共享定义展开施加体积预算与环引用退化保护。

use serde_json::{Map, Value};

/// 对齐 CPA schemaNameMapKeywords:值是"名字→子 schema"映射的关键字
fn is_name_map_keyword(key: &str) -> bool {
    // 对齐 CPA schemaNameMapKeywords(c558d320 起含 Draft-07 dependencies)
    matches!(
        key,
        "properties"
            | "patternProperties"
            | "dependentSchemas"
            | "dependencies"
            | "$defs"
            | "definitions"
    )
}

/// literal 关键字承载客户端数据而非子 schema(对齐 CPA literalValueKeywords / c558d320)。
/// 清洗与 $ref 内联须原样拷贝其值;内部长得像 schema 关键字的键是数据。
fn is_literal_value_keyword(key: &str) -> bool {
    matches!(key, "default" | "example" | "examples" | "const" | "enum")
}

/// 合并提示到 description(对齐 CPA mergeHint:已有相同提示不重复追加)
fn merge_hint(existing: &str, hint: &str) -> String {
    if existing.is_empty() {
        return hint.to_string();
    }
    if existing == hint
        || existing.starts_with(&format!("{hint} ("))
        || existing.contains(&format!("({hint})"))
    {
        return existing.to_string();
    }
    format!("{existing} ({hint})")
}

/// 向对象 description 追加提示
fn append_hint(map: &mut Map<String, Value>, hint: &str) {
    let existing = map
        .get("description")
        .and_then(|d| d.as_str())
        .unwrap_or("")
        .to_string();
    map.insert(
        "description".into(),
        Value::String(merge_hint(&existing, hint)),
    );
}

// --- Phase 1: 转换与提示 ---

/// 内联体积预算(对齐 CPA maxInlinedSchemaBytes):共享定义每引用各拷一份,超预算退化为类型化提示。
const MAX_INLINED_SCHEMA_BYTES: usize = 256 * 1024;

/// 退化引用拷贝目标 description 的上限(对齐 CPA maxFallbackDescriptionBytes)。
const MAX_FALLBACK_DESCRIPTION_BYTES: usize = 512;

/// 公开内联:保留 $defs/definitions,供 xAI 等非 clean 路径使用(对齐 CPA InlineLocalRefs)。
///
/// `None` = schema 不含任何 `$ref` 键(免 clone)。`Some` 可能与输入相等(字面量 `$ref`,
/// 如属性名或 default 实例数据),调用方需判断"确实发生内联"时须自行与输入比较。
pub(crate) fn inline_local_refs(schema: &Value) -> Option<Value> {
    inline_local_refs_rooted(schema, false)
}

/// 清洗路径内联(对齐 CPA inlineLocalRefsForClean / c558d320)。
/// 单键 `{"schema": ...}` 载体时对内层解析,避免相对 carrier 根查找全 miss。
#[cfg(test)]
fn inline_local_refs_for_clean(schema: &Value) -> Value {
    if !contains_ref(schema) {
        return schema.clone();
    }
    if let Value::Object(root_map) = schema
        && root_map.len() == 1
        && let Some(inner) = root_map.get("schema")
        && inner.is_object()
    {
        let resolved = resolve_schema_root(inner, &mut RefResolveState::new(), true);
        return Value::Object(Map::from_iter([("schema".to_string(), resolved)]));
    }
    inline_local_refs_rooted(schema, true).expect("contains_ref 已在函数入口确认")
}

/// `None` = schema 不含 `$ref`;`Some` 可能与输入相等(字面量 `$ref`),语义同 [`inline_local_refs`]。
fn inline_local_refs_rooted(schema: &Value, for_clean: bool) -> Option<Value> {
    if !contains_ref(schema) {
        return None;
    }
    Some(resolve_schema_root(
        schema,
        &mut RefResolveState::new(),
        for_clean,
    ))
}

fn contains_ref(v: &Value) -> bool {
    match v {
        Value::Object(m) => m.contains_key("$ref") || m.values().any(contains_ref),
        Value::Array(a) => a.iter().any(contains_ref),
        _ => false,
    }
}

/// 单次内联剩余预算(对齐 CPA refResolveState)。
struct RefResolveState {
    budget: usize,
}

impl RefResolveState {
    fn new() -> Self {
        Self {
            budget: MAX_INLINED_SCHEMA_BYTES,
        }
    }
}

fn sorted_keys(map: &Map<String, Value>) -> Vec<String> {
    let mut keys: Vec<String> = map.keys().cloned().collect();
    keys.sort();
    keys
}

/// 先解析 schema 本体再解析定义容器,避免预算花在随后会被剥掉的定义拷贝上。
fn resolve_schema_root(root: &Value, state: &mut RefResolveState, for_clean: bool) -> Value {
    let Value::Object(root_map) = root else {
        return resolve_local_refs(root, root, &mut Vec::new(), state, false, for_clean);
    };

    let mut out = Map::with_capacity(root_map.len());
    for key in sorted_keys(root_map) {
        let item = &root_map[&key];
        match key.as_str() {
            "$defs" | "definitions" => {
                if !for_clean {
                    // 占位,本体解析完后再填
                    out.insert(key, Value::Null);
                }
            }
            "$ref" => {
                out.insert(key, item.clone());
            }
            _ => {
                out.insert(
                    key.clone(),
                    resolve_schema_entry(root, &key, item, &mut Vec::new(), state, for_clean),
                );
            }
        }
    }

    // 根级 $ref 展开后兄弟关键字覆盖目标(对齐 resolveLocalRefs)
    if let Some(Value::String(ref_)) = root_map.get("$ref")
        && let Some(ptr) = ref_.strip_prefix("#/")
        && let Some(target) = resolve_json_pointer(root, ptr)
    {
        let size = target_expansion_size(target, for_clean);
        if size <= state.budget {
            state.budget -= size;
            let mut active = vec![ref_.clone()];
            let resolved_target =
                resolve_local_refs(root, target, &mut active, state, false, for_clean);
            if let Value::Object(target_map) = resolved_target {
                let mut merged = Map::with_capacity(target_map.len() + out.len());
                for k in sorted_keys(&target_map) {
                    merged.insert(k.clone(), target_map[&k].clone());
                }
                for k in sorted_keys(&out) {
                    if k != "$ref" {
                        merged.insert(k.clone(), out[&k].clone());
                    }
                }
                out = merged;
            } else {
                out = resolve_ref_fallback(
                    root,
                    &out,
                    target,
                    ref_,
                    &mut Vec::new(),
                    state,
                    for_clean,
                );
            }
        } else {
            out = resolve_ref_fallback(root, &out, target, ref_, &mut Vec::new(), state, for_clean);
        }
        out.shift_remove("$ref");
    }

    if !for_clean {
        for key in ["$defs", "definitions"] {
            if let Some(item) = root_map.get(key) {
                out.insert(
                    key.to_string(),
                    resolve_schema_entry(root, key, item, &mut Vec::new(), state, false),
                );
            }
        }
    }

    Value::Object(out)
}

fn target_expansion_size(value: &Value, for_clean: bool) -> usize {
    if !for_clean {
        return json_value_size(value);
    }
    clean_expansion_size(value, false)
}

fn clean_expansion_size(value: &Value, in_name_map: bool) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(_) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => json_string_encoded_size(s),
        Value::Array(arr) => {
            let mut size = 2;
            for item in arr {
                size += clean_expansion_size(item, false) + 1;
                if size > MAX_INLINED_SCHEMA_BYTES + 1 {
                    return MAX_INLINED_SCHEMA_BYTES + 1;
                }
            }
            size
        }
        Value::Object(map) => {
            let mut size = 2;
            for (key, item) in map {
                if !in_name_map && (key == "$defs" || key == "definitions") {
                    continue;
                }
                let mut child_in_name_map = false;
                if !in_name_map {
                    if is_literal_value_keyword(key) {
                        size += json_string_encoded_size(key) + 1 + json_value_size(item) + 1;
                        if size > MAX_INLINED_SCHEMA_BYTES + 1 {
                            return MAX_INLINED_SCHEMA_BYTES + 1;
                        }
                        continue;
                    }
                    if is_name_map_keyword(key) {
                        child_in_name_map = true;
                    }
                }
                size += json_string_encoded_size(key)
                    + 1
                    + clean_expansion_size(item, child_in_name_map)
                    + 1;
                if size > MAX_INLINED_SCHEMA_BYTES + 1 {
                    return MAX_INLINED_SCHEMA_BYTES + 1;
                }
            }
            size
        }
    }
}

/// 估算编码体积(含 Go encoding/json 默认 HTML 转义),用于内联预算。
fn json_value_size(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(_) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => json_string_encoded_size(s),
        Value::Array(arr) => {
            let mut size = 2;
            for item in arr {
                size += json_value_size(item) + 1;
            }
            size
        }
        Value::Object(map) => {
            let mut size = 2;
            for (key, item) in map {
                size += json_string_encoded_size(key) + 1 + json_value_size(item) + 1;
            }
            size
        }
    }
}

/// JSON 字符串编码长度(含引号),对齐 Go encoding/json HTML escape。
fn json_string_encoded_size(s: &str) -> usize {
    let bytes = s.as_bytes();
    let mut size = 2;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        match c {
            b'\n' | b'\r' | b'\t' => size += 2,
            c if c < 0x20 => size += 6,
            b'"' | b'\\' => size += 2,
            b'<' | b'>' | b'&' => size += 6,
            c if c < 0x80 => size += 1,
            0xe2 if i + 2 < bytes.len()
                && bytes[i + 1] == 0x80
                && (bytes[i + 2] == 0xa8 || bytes[i + 2] == 0xa9) =>
            {
                size += 6;
                i += 2;
            }
            _ => size += 1,
        }
        i += 1;
    }
    size
}

fn resolve_local_refs(
    root: &Value,
    value: &Value,
    active: &mut Vec<String>,
    state: &mut RefResolveState,
    in_name_map: bool,
    for_clean: bool,
) -> Value {
    match value {
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|item| resolve_local_refs(root, item, active, state, false, for_clean))
                .collect(),
        ),
        Value::Object(map) => {
            if !in_name_map
                && let Some(Value::String(ref_)) = map.get("$ref")
                && let Some(ptr) = ref_.strip_prefix("#/")
                && let Some(target) = resolve_json_pointer(root, ptr)
            {
                if active.contains(ref_) {
                    return Value::Object(resolve_ref_fallback(
                        root, map, target, ref_, active, state, for_clean,
                    ));
                }
                let size = target_expansion_size(target, for_clean);
                if size > state.budget {
                    return Value::Object(resolve_ref_fallback(
                        root, map, target, ref_, active, state, for_clean,
                    ));
                }
                state.budget -= size;
                active.push(ref_.clone());
                let resolved_target =
                    resolve_local_refs(root, target, active, state, false, for_clean);
                active.pop();
                if let Value::Object(target_map) = resolved_target {
                    let mut out = Map::with_capacity(target_map.len() + map.len());
                    for key in sorted_keys(&target_map) {
                        if for_clean && (key == "$defs" || key == "definitions") {
                            continue;
                        }
                        out.insert(key.clone(), target_map[&key].clone());
                    }
                    for key in sorted_keys(map) {
                        if key == "$ref" {
                            continue;
                        }
                        if for_clean && (key == "$defs" || key == "definitions") {
                            continue;
                        }
                        out.insert(
                            key.clone(),
                            resolve_schema_entry(root, &key, &map[&key], active, state, for_clean),
                        );
                    }
                    return Value::Object(out);
                }
            }

            let mut out = Map::with_capacity(map.len());
            for key in sorted_keys(map) {
                if for_clean && !in_name_map && (key == "$defs" || key == "definitions") {
                    continue;
                }
                out.insert(
                    key.clone(),
                    resolve_schema_entry(root, &key, &map[&key], active, state, for_clean),
                );
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// 环/超预算退化:仍解析兄弟子 schema,literal 原样(对齐 CPA resolveRefFallback)。
fn resolve_ref_fallback(
    root: &Value,
    node: &Map<String, Value>,
    target: &Value,
    ref_: &str,
    active: &mut Vec<String>,
    state: &mut RefResolveState,
    for_clean: bool,
) -> Map<String, Value> {
    let mut out = cyclic_ref_fallback(node, target, ref_);
    // 退化拷贝的目标 description 计入预算;超限只留短 hint
    if let Value::Object(target_map) = target
        && let Some(Value::String(description)) = target_map.get("description")
        && !description.is_empty()
        && description.len() <= MAX_FALLBACK_DESCRIPTION_BYTES
        && !node.contains_key("description")
    {
        let cost = json_string_encoded_size(description);
        if cost > state.budget {
            out.insert(
                "description".to_string(),
                Value::String(format!("See: {}", ref_name(ref_))),
            );
        } else {
            state.budget -= cost;
        }
    }
    for key in sorted_keys(node) {
        if key == "$ref" || key == "description" {
            continue;
        }
        if for_clean && (key == "$defs" || key == "definitions") {
            out.shift_remove(&key);
            continue;
        }
        out.insert(
            key.clone(),
            resolve_schema_entry(root, &key, &node[&key], active, state, for_clean),
        );
    }
    out
}

/// 解析单个 map 条目:literal 深拷贝不解析;name-map 下同名键是属性名仍作 schema。
fn resolve_schema_entry(
    root: &Value,
    key: &str,
    item: &Value,
    active: &mut Vec<String>,
    state: &mut RefResolveState,
    for_clean: bool,
) -> Value {
    if is_literal_value_keyword(key) {
        return item.clone();
    }
    if is_name_map_keyword(key)
        && let Value::Object(name_map) = item
    {
        let mut out = Map::with_capacity(name_map.len());
        for name in sorted_keys(name_map) {
            out.insert(
                name.clone(),
                resolve_local_refs(root, &name_map[&name], active, state, false, for_clean),
            );
        }
        return Value::Object(out);
    }
    resolve_local_refs(root, item, active, state, false, for_clean)
}

/// JSON Pointer 解析(~0/~1 反转义)
fn resolve_json_pointer<'a>(root: &'a Value, pointer: &str) -> Option<&'a Value> {
    let mut current = root;
    for raw in pointer.split('/') {
        let part = raw.replace("~1", "/").replace("~0", "~");
        match current {
            Value::Object(map) => current = map.get(&part)?,
            Value::Array(arr) => {
                let idx: usize = part.parse().ok()?;
                current = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(current)
}

/// 环引用退化:保留 type/nullable/description(超长 description 省略),追加 `"See: <name>"` 提示
fn cyclic_ref_fallback(
    node: &Map<String, Value>,
    target: &Value,
    ref_: &str,
) -> Map<String, Value> {
    let mut out = Map::new();
    if let Value::Object(t) = target {
        for key in ["type", "nullable", "description"] {
            if let Some(v) = t.get(key) {
                if key == "description"
                    && let Value::String(d) = v
                    && d.len() > MAX_FALLBACK_DESCRIPTION_BYTES
                {
                    continue;
                }
                out.insert(key.to_string(), v.clone());
            }
        }
    }
    for (key, v) in node {
        if key != "$ref" {
            out.insert(key.clone(), v.clone());
        }
    }
    let hint = format!("See: {}", ref_name(ref_));
    append_hint(&mut out, &hint);
    out
}

/// 取 $ref 最后一段作为定义名
fn ref_name(ref_: &str) -> String {
    match ref_.rfind('/') {
        Some(i) if i + 1 < ref_.len() => ref_[i + 1..].replace("~1", "/").replace("~0", "~"),
        _ => ref_.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // --- 从 gemini_schema.rs 迁移的 $ref 内联单元测试(CPA c558d320 / Issue #6732)---

    #[test]
    fn test_issue6732_inline_local_defs() {
        let input = json!({
            "type": "object",
            "properties": {"person": {"$ref": "#/$defs/Person"}},
            "required": ["person"],
            "$defs": {
                "Person": {
                    "type": "object",
                    "properties": {"name": {"type": "string"}},
                    "required": ["name"]
                }
            }
        });
        let out = inline_local_refs(&input).unwrap();
        assert_eq!(
            out["properties"]["person"]["properties"]["name"]["type"], "string",
            "{out}"
        );
        assert!(
            out.get("$defs").is_some(),
            "inline_local_refs preserves $defs: {out}"
        );
        assert!(!out.to_string().contains("See: Person"), "{out}");
    }

    #[test]
    fn test_issue6732_inline_property_reuse() {
        let input = json!({
            "type": "object",
            "properties": {
                "billing": {"type": "object", "properties": {"zip": {"type": "string"}}},
                "shipping": {"$ref": "#/properties/billing"}
            }
        });
        let out = inline_local_refs(&input).unwrap();
        assert_eq!(
            out["properties"]["shipping"]["properties"]["zip"]["type"], "string",
            "{out}"
        );
    }

    #[test]
    fn test_issue6732_reuse_same_definition_twice() {
        let input = json!({
            "type": "object",
            "properties": {
                "billing": {"$ref": "#/$defs/Address"},
                "shipping": {"$ref": "#/$defs/Address"}
            },
            "$defs": {"Address": {"type": "object", "properties": {"zip": {"type": "string"}}}}
        });
        let out = inline_local_refs(&input).unwrap();
        for field in ["billing", "shipping"] {
            assert_eq!(
                out["properties"][field]["properties"]["zip"]["type"], "string",
                "{field} lost: {out}"
            );
        }
    }

    #[test]
    fn test_issue6732_wrapped_schema_resolves_against_inner_root() {
        let inner = json!({
            "type": "object",
            "properties": {"person": {"$ref": "#/$defs/Person"}},
            "required": ["person"],
            "$defs": {
                "Person": {
                    "type": "object",
                    "properties": {"name": {"type": "string"}},
                    "required": ["name"]
                }
            }
        });
        let wrapped = json!({"schema": inner});
        let out = inline_local_refs_for_clean(&wrapped);
        assert_eq!(
            out["schema"]["properties"]["person"]["properties"]["name"]["type"], "string",
            "{out}"
        );
        assert!(out["schema"].get("$defs").is_none(), "{out}");
        assert!(!out.to_string().contains("See: Person"), "{out}");
    }

    #[test]
    fn test_issue6732_inline_local_refs_leaves_literal_refs() {
        let input = json!({
            "type": "object",
            "properties": {
                "a": {
                    "type": "object",
                    "default": {"$ref": "#/$defs/Person"}
                }
            },
            "$defs": {
                "Person": {
                    "type": "object",
                    "properties": {"name": {"type": "string"}}
                }
            }
        });
        let got = inline_local_refs(&input).unwrap();
        assert_eq!(
            got["properties"]["a"]["default"]["$ref"], "#/$defs/Person",
            "literal $ref inside default was expanded: {got}"
        );
        assert!(
            got["properties"]["a"]["default"]
                .get("properties")
                .is_none(),
            "literal $ref inside default was expanded: {got}"
        );
        assert!(
            got["$defs"]["Person"]["properties"]["name"].is_object(),
            "InlineLocalRefs must not strip definitions: {got}"
        );
    }

    #[test]
    fn test_issue6732_properties_named_default_and_type_remain_schemas() {
        let input = json!({
            "type": "object",
            "properties": {
                "default": {"$ref": "#/$defs/Person"},
                "type": {"type": "string", "title": "Kind"}
            },
            "$defs": {
                "Person": {
                    "type": "object",
                    "properties": {"name": {"type": "string"}}
                }
            }
        });
        let out = inline_local_refs(&input).unwrap();
        assert_eq!(
            out["properties"]["default"]["properties"]["name"]["type"], "string",
            "{out}"
        );
    }

    #[test]
    fn test_issue6732_expansion_budget_bounds_shared_defs() {
        let mut defs = serde_json::Map::new();
        defs.insert(
            "leaf0".to_string(),
            json!({
                "type": "string",
                "description": "leaf leaf leaf leaf leaf leaf leaf leaf leaf leaf"
            }),
        );
        for i in 0..13 {
            let target = if i == 0 {
                "leaf0".to_string()
            } else {
                format!("D{}", i - 1)
            };
            defs.insert(
                format!("D{i}"),
                json!({
                    "type": "object",
                    "properties": {
                        "a": {"$ref": format!("#/$defs/{target}")},
                        "b": {"$ref": format!("#/$defs/{target}")}
                    }
                }),
            );
        }
        let input = json!({
            "type": "object",
            "properties": {"leaf": {"$ref": "#/$defs/D12"}},
            "$defs": defs
        });
        let out = inline_local_refs(&input).unwrap();
        let s = out.to_string();
        assert!(
            s.len() < 512 * 1024,
            "diamond expansion unbounded: {} bytes",
            s.len()
        );
        assert!(out["properties"].get("leaf").is_some(), "{out}");
        assert!(
            out["properties"]["leaf"]["properties"]["a"]["properties"]
                .get("a")
                .is_some(),
            "outer levels should still expand: {out}"
        );
        assert!(
            out.get("$defs").is_some(),
            "inline_local_refs preserves $defs: {out}"
        );
    }

    #[test]
    fn test_issue6732_unused_definitions_do_not_consume_expansion_budget() {
        let big = "x".repeat(280 * 1024);
        let input = json!({
            "type": "object",
            "properties": {"a": {"$ref": "#/$defs/S"}},
            "$defs": {
                "Unused": {"type": "string", "description": big},
                "S": {"type": "string"}
            }
        });
        let out = inline_local_refs(&input).unwrap();
        assert_eq!(out["properties"]["a"]["type"], "string", "{out}");
        assert!(!out["properties"].to_string().contains("See: S"), "{out}");
    }

    #[test]
    fn test_issue6732_budget_fallback_does_not_copy_large_descriptions() {
        let big = "x".repeat(280 * 1024);
        let input = json!({
            "type": "object",
            "properties": {
                "a": {"$ref": "#/$defs/Big"},
                "b": {"$ref": "#/$defs/Big"},
                "c": {"$ref": "#/$defs/Big"},
                "d": {"$ref": "#/$defs/Big"},
                "e": {"$ref": "#/$defs/Big"},
                "f": {"$ref": "#/$defs/Big"},
                "g": {"$ref": "#/$defs/Big"},
                "h": {"$ref": "#/$defs/Big"}
            },
            "$defs": {
                "Big": {
                    "type": "object",
                    "description": big,
                    "properties": {"name": {"type": "string"}}
                }
            }
        });
        let out = inline_local_refs(&input).unwrap();
        let props_len = out["properties"].to_string().len();
        assert!(
            props_len < 64 * 1024,
            "large desc fan-out in properties: {props_len} bytes"
        );
        assert!(
            out.to_string().len() < 512 * 1024,
            "large desc fan-out total: {} bytes",
            out.to_string().len()
        );
    }

    #[test]
    fn test_issue6732_array_ref_with_explicit_type_keeps_target_items() {
        let input = json!({
            "type": "object",
            "properties": {
                "rows": {
                    "type": "array",
                    "$ref": "#/$defs/Rows"
                }
            },
            "$defs": {
                "Rows": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {"name": {"type": "string"}}
                    }
                }
            }
        });
        let out = inline_local_refs(&input).unwrap();
        assert_eq!(
            out["properties"]["rows"]["items"]["properties"]["name"]["type"], "string",
            "target items clobbered: {out}"
        );
    }

    #[test]
    fn test_issue6732_property_named_ref_remains_property() {
        let input = json!({
            "type": "object",
            "properties": {"$ref": {"type": "string"}}
        });
        let out = inline_local_refs(&input).unwrap();
        assert_eq!(out["properties"]["$ref"]["type"], "string", "{out}");
        assert!(!out.to_string().contains("See:"), "{out}");
    }

    #[test]
    fn test_issue6732_inline_local_refs_definition_names_keep_schema_semantics() {
        let input = json!({
            "$defs": {
                "S": {"type": "string"},
                "properties": {"type": "object", "default": {"$ref": "#/$defs/S"}},
                "default": {
                    "type": "object",
                    "properties": {"x": {"$ref": "#/$defs/S"}}
                }
            }
        });
        let got = inline_local_refs(&input).unwrap();
        assert_eq!(
            got["$defs"]["properties"]["default"]["$ref"], "#/$defs/S",
            "literal default inside def named properties expanded: {got}"
        );
        assert_eq!(
            got["$defs"]["default"]["properties"]["x"]["type"], "string",
            "def named default not resolved: {got}"
        );
    }

    #[test]
    fn test_issue6732_dependencies_name_map_keeps_schema_semantics() {
        let input = json!({
            "type": "object",
            "dependencies": {
                "default": {"properties": {"x": {"$ref": "#/definitions/S"}}}
            },
            "definitions": {"S": {"type": "string"}}
        });
        let got = inline_local_refs(&input).unwrap();
        assert_eq!(
            got["dependencies"]["default"]["properties"]["x"]["type"], "string",
            "{got}"
        );
        assert!(
            got["dependencies"]["default"]["properties"]["x"]
                .get("$ref")
                .is_none(),
            "{got}"
        );
    }

    #[test]
    fn test_issue6732_target_nested_definitions_exempt_from_budget() {
        let big = "x".repeat(280 * 1024);
        let person = json!({
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "$defs": {"Unused": {"type": "string", "description": big}}
        });
        let property_ref = json!({
            "type": "object",
            "properties": {"person": {"$ref": "#/$defs/Person"}},
            "$defs": {"Person": person}
        });
        let root_ref = json!({
            "$ref": "#/$defs/Person",
            "$defs": {"Person": person}
        });
        for (name, input) in [("propertyRef", property_ref), ("rootRef", root_ref)] {
            let out = inline_local_refs_for_clean(&input);
            let name_path = if name == "rootRef" {
                &out["properties"]["name"]["type"]
            } else {
                &out["properties"]["person"]["properties"]["name"]["type"]
            };
            assert_eq!(name_path, "string", "{name}: {out}");
            assert!(out.get("$defs").is_none(), "{name}: {out}");
        }
    }

    #[test]
    fn test_issue6732_budget_fallback_still_resolves_siblings() {
        let big = "x".repeat(280 * 1024);
        let input = json!({
            "type": "object",
            "properties": {
                "a": {
                    "$ref": "#/$defs/Big",
                    "properties": {"x": {"$ref": "#/$defs/S"}}
                }
            },
            "$defs": {
                "Big": {"type": "object", "description": big},
                "S": {"type": "string"}
            }
        });
        let out = inline_local_refs(&input).unwrap();
        assert_eq!(
            out["properties"]["a"]["properties"]["x"]["type"], "string",
            "{out}"
        );
        assert!(!out["properties"].to_string().contains("\"$ref\""), "{out}");
    }

    #[test]
    fn test_issue6732_ref_sibling_name_map_references_still_expand() {
        let input = json!({
            "type": "object",
            "properties": {
                "a": {
                    "$ref": "#/$defs/Base",
                    "properties": {"x": {"$ref": "#/$defs/S"}}
                }
            },
            "$defs": {
                "Base": {"type": "object"},
                "S": {"type": "string"}
            }
        });
        let out = inline_local_refs(&input).unwrap();
        assert_eq!(
            out["properties"]["a"]["properties"]["x"]["type"], "string",
            "{out}"
        );
    }

    #[test]
    fn test_issue6732_small_target_fan_out_stays_bounded() {
        let mut props = serde_json::Map::new();
        for i in 0..2000 {
            props.insert(format!("p{i}"), json!({"$ref": "#/$defs/S"}));
        }
        let input = json!({
            "type": "object",
            "properties": props,
            "$defs": {
                "S": {"type": "string", "description": "x".repeat(512)}
            }
        });
        let out = inline_local_refs(&input).unwrap();
        let n = out.to_string().len();
        assert!(n < 512 * 1024, "small-target fan-out = {n}");
    }

    #[test]
    fn test_c558d320_property_named_ref_string_value_not_hinted() {
        let input = json!({
            "type": "object",
            "properties": {
                "$ref": "https://example.com/schemas/thing.json"
            }
        });
        let out = inline_local_refs(&input).unwrap();
        assert!(!out.to_string().contains("See:"), "{out}");
        assert_eq!(
            out["properties"]["$ref"], "https://example.com/schemas/thing.json",
            "property named $ref altered: {out}"
        );
    }

    #[test]
    fn test_issue6732_clean_inlining_strips_definitions_from_intermediate() {
        let person = json!({
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "$defs": {
                "Unused": {
                    "type": "string",
                    "description": "x".repeat(280 * 1024)
                }
            }
        });
        let input = json!({
            "type": "object",
            "properties": {
                "p0": {"$ref": "#/$defs/Person"},
                "p1": {"$ref": "#/$defs/Person"}
            },
            "$defs": {"Person": person}
        });
        let got = inline_local_refs_for_clean(&input);
        let n = got.to_string().len();
        assert!(n < 64 * 1024, "clean inlining intermediate = {n}");
        assert!(got.get("$defs").is_none(), "{got}");
        assert!(got.pointer("/properties/p0/$defs").is_none(), "{got}");
        assert_eq!(
            got["properties"]["p1"]["properties"]["name"]["type"], "string",
            "{got}"
        );
    }

    #[test]
    fn test_issue6732_omitted_fallback_description_not_charged() {
        let input = json!({
            "type": "object",
            "properties": {
                "a": {"$ref": "#/$defs/A"},
                "b": {"$ref": "#/$defs/B"}
            },
            "$defs": {
                "A": {
                    "type": "string",
                    "description": "x".repeat(262142)
                },
                "B": {
                    "type": "object",
                    "properties": {"name": {"type": "string"}}
                }
            }
        });
        let out = inline_local_refs(&input).unwrap();
        assert_eq!(
            out["properties"]["b"]["properties"]["name"]["type"], "string",
            "{out}"
        );
    }

    #[test]
    fn test_issue6732_escaped_description_fan_out_stays_bounded() {
        let mut props = serde_json::Map::new();
        for i in 0..8 {
            props.insert(format!("p{i}"), json!({"$ref": "#/$defs/Big"}));
        }
        let input = json!({
            "type": "object",
            "properties": props,
            "$defs": {
                "Big": {
                    "type": "object",
                    "description": "<".repeat(32 * 1024),
                    "properties": {"name": {"type": "string"}}
                }
            }
        });
        let out = inline_local_refs(&input).unwrap();
        let n = out.to_string().len();
        assert!(n < 512 * 1024, "escaped-description fan-out = {n}");
    }

    #[test]
    fn test_issue6732_nested_unused_definitions_graph_does_not_consume_budget() {
        let mut nested_defs = serde_json::Map::new();
        nested_defs.insert(
            "Leaf".to_string(),
            json!({
                "type": "string",
                "description": "x".repeat(1024)
            }),
        );
        for i in 0..256 {
            nested_defs.insert(
                format!("U{i}"),
                json!({"$ref": "#/properties/a/$defs/Leaf"}),
            );
        }
        let input = json!({
            "type": "object",
            "properties": {
                "person": {"$ref": "#/$defs/Person"},
                "a": {
                    "type": "object",
                    "$defs": nested_defs
                }
            },
            "required": ["person"],
            "$defs": {
                "Person": {
                    "type": "object",
                    "properties": {"name": {"type": "string"}},
                    "required": ["name"]
                }
            }
        });
        let out = inline_local_refs(&input).unwrap();
        assert_eq!(
            out["properties"]["person"]["properties"]["name"]["type"], "string",
            "{out}"
        );
    }
}
