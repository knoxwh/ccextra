// Chat / Responses 共用的 `tool_result` 顺序对齐辅助

use serde_json::Value;
use std::borrow::Cow;

/// 按 preceding tool_use 顺序排列 tool_result;非结果块保留在原索引位置。
/// 数量或 ID 无法一一匹配、或本身已对齐时零克隆借用原值(对齐 CPA AlignClaudeToolResults)。
pub(crate) fn align_tool_results<'a>(
    content: &'a Value,
    preceding_tool_use_ids: &[String],
) -> Cow<'a, Value> {
    let Some(blocks) = content.as_array() else {
        return Cow::Borrowed(content);
    };
    if preceding_tool_use_ids.is_empty() {
        return Cow::Borrowed(content);
    }

    let mut tool_results = Vec::new();
    let mut tool_result_slots = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        if block.get("type").and_then(|t| t.as_str()) == Some("tool_result") {
            tool_results.push(block);
            tool_result_slots.push(index);
        }
    }
    if tool_results.len() != preceding_tool_use_ids.len() {
        return Cow::Borrowed(content);
    }

    let mut reordered_indices = Vec::with_capacity(tool_results.len());
    let mut used = vec![false; tool_results.len()];
    let mut already_aligned = true;
    for (pos, tool_use_id) in preceding_tool_use_ids.iter().enumerate() {
        let Some(index) = tool_results.iter().enumerate().find_map(|(index, result)| {
            (!used[index]
                && !tool_use_id.is_empty()
                && result.get("tool_use_id").and_then(|id| id.as_str()) == Some(tool_use_id))
            .then_some(index)
        }) else {
            return Cow::Borrowed(content);
        };
        used[index] = true;
        if index != pos {
            already_aligned = false;
        }
        reordered_indices.push(index);
    }
    if already_aligned {
        return Cow::Borrowed(content);
    }

    let mut ordered = blocks.clone();
    for (slot, src_idx) in tool_result_slots.into_iter().zip(reordered_indices) {
        ordered[slot] = tool_results[src_idx].clone();
    }
    Cow::Owned(Value::Array(ordered))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_align_tool_results_preserves_non_result_slots() {
        // 对齐 CPA 8564142f:非结果块留在原索引,结果块按 tool_use 顺序回填结果槽位
        let content = json!([
            {"type": "tool_result", "tool_use_id": "call_2", "content": "two"},
            {"type": "text", "text": "extra user text"},
            {"type": "tool_result", "tool_use_id": "call_1", "content": "one"}
        ]);
        let aligned = align_tool_results(&content, &["call_1".into(), "call_2".into()]);
        let parts = aligned.as_array().unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0]["tool_use_id"], "call_1");
        assert_eq!(parts[1]["text"], "extra user text");
        assert_eq!(parts[2]["tool_use_id"], "call_2");

        let leading = json!([
            {"type": "text", "text": "leading text"},
            {"type": "tool_result", "tool_use_id": "call_2", "content": "two"},
            {"type": "tool_result", "tool_use_id": "call_1", "content": "one"}
        ]);
        let aligned = align_tool_results(&leading, &["call_1".into(), "call_2".into()]);
        assert!(matches!(aligned, Cow::Owned(_)));
        let parts = aligned.as_array().unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0]["text"], "leading text");
        assert_eq!(parts[1]["tool_use_id"], "call_1");
        assert_eq!(parts[2]["tool_use_id"], "call_2");

        // 本身已对齐时不深克隆
        let in_order = json!([
            {"type": "tool_result", "tool_use_id": "call_1", "content": "one"},
            {"type": "tool_result", "tool_use_id": "call_2", "content": "two"}
        ]);
        let borrowed = align_tool_results(&in_order, &["call_1".into(), "call_2".into()]);
        assert!(matches!(borrowed, Cow::Borrowed(_)));
    }
}
