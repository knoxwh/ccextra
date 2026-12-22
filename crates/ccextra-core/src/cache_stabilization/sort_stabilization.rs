//! PR-E8：对 `<system-reminder>` 块列表进行确定性排序。
//!
//! Claude Code 会在系统提示中注入 `<system-reminder>` 块，其正文是无序列表
//! ——即技能列表和延迟工具列表。列表顺序在轮次之间并不稳定，因此即使逻辑内容
//! 相同，cache prefix 字节也会发生 drift。
//!
//! 本模块对这些块内的列表项进行确定性排序（按字母序），与 cccf 的
//! `sort-stabilization` 扩展保持一致。
//! 工具定义排序已由 [`sort_tools_deterministically`](super::tool_def_normalize::sort_tools_deterministically) 处理，此处不重复。
//!
//! # 范围
//!
//! - Anthropic：`system`（字符串或块数组，带标签）、`messages[].role == "system"`（带标签或无标签）、
//!   `messages[].role == "user"` 的 `text` 块与 `tool_result.content`（仅 `<system-reminder>` 内）
//! - OpenAI Chat：`messages[].role in (system, developer, user)` 的 content（仅 `<system-reminder>` 内）
//! - OpenAI Responses：`instructions` + `input[].role in (system, developer, user)` 的 content（仅 `<system-reminder>` 内）
//!
//! 仅重写文本中含技能或延迟工具标记的块；其他系统文本保持不变。幂等：对
//! 已排序的输入再执行一次是空操作。

use crate::cache_stabilization::drift_detector::ApiKind;
use serde_json::Value;
use std::sync::LazyLock;

/// 编译好的内联（非锚定）技能块匹配器。捕获技能列表 `<system-reminder>`
/// 块的头部 / 条目 / 结束标签，该块可出现在更大的系统提示中的任意位置。
///
/// 之前的版本将模式锚定到 `^...$`，只有当 *整个* 系统字符串恰好是一个技能块
/// 时才能匹配。实际的 Claude Code 系统提示把该块嵌入在字符串中间（前面有
/// 身份文本，后面有其他提醒），因此锚定模式永远无法匹配，排序成了静默空操作。
static SKILLS_BLOCK: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(<system-reminder>\nThe following skills are available[^\n]*\n+)(- [\s\S]+?)(\n+</system-reminder>)",
    )
    .expect("valid")
});

/// 编译好的内联延迟工具块匹配器：捕获系统提示中任意位置的延迟工具
/// `<system-reminder>` 块的头部 / 工具列表 / 结束标签。
static DEFERRED_BLOCK: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(<system-reminder>\nThe following deferred tools are now available[^\n]*\n)([\s\S]+?)(\n+</system-reminder>)",
    )
    .expect("valid")
});

/// 对系统提示内的技能和延迟工具列表块进行确定性排序。返回被修改的块数量。
pub fn stabilize_block_sort(body: &mut Value, kind: ApiKind) -> usize {
    let skills_re = &*SKILLS_BLOCK;
    let deferred_re = &*DEFERRED_BLOCK;
    let mut count = 0;

    match kind {
        ApiKind::Anthropic => {
            count += sort_anthropic_system(body, skills_re, deferred_re);
            count += sort_anthropic_messages(body, skills_re, deferred_re);
        }
        ApiKind::OpenAiChat => {
            count += sort_openai_messages(body, "messages", false, skills_re, deferred_re);
        }
        ApiKind::OpenAiResponses => {
            if let Some(Value::String(s)) = body.get_mut("instructions") {
                count += sort_system_text(s, skills_re, deferred_re);
            }
            count += sort_openai_messages(body, "input", true, skills_re, deferred_re);
        }
    }

    count
}

/// Anthropic `system`：字符串或 `{type:"text",text}` 块数组。
fn sort_anthropic_system(
    body: &mut Value,
    skills_re: &regex::Regex,
    deferred_re: &regex::Regex,
) -> usize {
    let Some(system) = body.get_mut("system") else {
        return 0;
    };
    match system {
        Value::String(s) => sort_system_text(s, skills_re, deferred_re),
        Value::Array(blocks) => {
            let mut n = 0;
            for block in blocks.iter_mut() {
                if block.get("type").and_then(|t| t.as_str()) == Some("text")
                    && let Some(Value::String(text)) = block.get_mut("text")
                {
                    n += sort_system_text(text, skills_re, deferred_re);
                }
            }
            n
        }
        _ => 0,
    }
}

/// Anthropic `messages[]`：
/// - `role == "system"`：支持带 `<system-reminder>` 标签及无标签列表；
/// - `role == "user"`：仅排序 `<system-reminder>` 标签内列表，覆盖 `text` 块与 `tool_result.content`。
fn sort_anthropic_messages(
    body: &mut Value,
    skills_re: &regex::Regex,
    deferred_re: &regex::Regex,
) -> usize {
    let Some(Value::Array(messages)) = body.get_mut("messages") else {
        return 0;
    };
    let mut n = 0;
    for msg in messages.iter_mut() {
        let role = msg.get("role").and_then(Value::as_str);
        match role {
            Some("system") => match msg.get_mut("content") {
                Some(Value::String(s)) => {
                    n += sort_system_text_with_untagged(s, skills_re, deferred_re);
                }
                Some(Value::Array(blocks)) => {
                    for block in blocks.iter_mut() {
                        if block.get("type").and_then(Value::as_str) == Some("text")
                            && let Some(Value::String(text)) = block.get_mut("text")
                        {
                            n += sort_system_text_with_untagged(text, skills_re, deferred_re);
                        }
                    }
                }
                _ => {}
            },
            Some("user") => match msg.get_mut("content") {
                Some(Value::String(s)) => {
                    n += sort_system_text(s, skills_re, deferred_re);
                }
                Some(Value::Array(blocks)) => {
                    for block in blocks.iter_mut() {
                        match block.get("type").and_then(Value::as_str) {
                            Some("text") => {
                                if let Some(Value::String(text)) = block.get_mut("text") {
                                    n += sort_system_text(text, skills_re, deferred_re);
                                }
                            }
                            Some("tool_result") => match block.get_mut("content") {
                                Some(Value::String(s)) => {
                                    n += sort_system_text(s, skills_re, deferred_re);
                                }
                                Some(Value::Array(inner)) => {
                                    for part in inner.iter_mut() {
                                        if part.get("type").and_then(Value::as_str) == Some("text")
                                            && let Some(Value::String(text)) = part.get_mut("text")
                                        {
                                            n += sort_system_text(text, skills_re, deferred_re);
                                        }
                                    }
                                }
                                _ => {}
                            },
                            _ => {}
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    n
}

/// OpenAI Chat/Responses 消息：`body[messages_key][]`，其中
/// `role in (system, developer, user)`。`sort_system_text` 仅匹配
/// `<system-reminder>...</system-reminder>` 内列表，保证 user 普通正文不受影响。
fn sort_openai_messages(
    body: &mut Value,
    messages_key: &str,
    responses_parts: bool,
    skills_re: &regex::Regex,
    deferred_re: &regex::Regex,
) -> usize {
    let Some(Value::Array(messages)) = body.get_mut(messages_key) else {
        return 0;
    };
    let mut n = 0;
    for msg in messages.iter_mut() {
        let eligible = matches!(
            msg.get("role").and_then(|r| r.as_str()),
            Some("system" | "developer" | "user")
        );
        if !eligible {
            continue;
        }
        match msg.get_mut("content") {
            Some(Value::String(s)) => {
                n += sort_system_text(s, skills_re, deferred_re);
            }
            Some(Value::Array(parts)) => {
                for part in parts.iter_mut() {
                    let is_text = match part.get("type").and_then(|t| t.as_str()) {
                        Some("text") => true,
                        Some("input_text" | "output_text") => responses_parts,
                        _ => false,
                    };
                    if is_text && let Some(Value::String(text)) = part.get_mut("text") {
                        n += sort_system_text(text, skills_re, deferred_re);
                    }
                }
            }
            _ => {}
        }
    }
    n
}

/// 对单个系统文本字符串内的任意技能/延迟工具列表块进行排序。返回被修改的
/// 块数量（0、1 或更多）。
fn sort_system_text(s: &mut String, skills_re: &regex::Regex, deferred_re: &regex::Regex) -> usize {
    let mut n = 0;
    if s.contains("The following skills are available") {
        n += sort_skills_block(s, skills_re);
    }
    if s.contains("deferred tools are now available") {
        n += sort_deferred_block(s, deferred_re);
    }
    n
}

/// 对 `s` 中每个技能列表块的条目进行排序。正则表达式内联匹配该块
/// （在字符串中的任意位置），因此所有出现位置都通过带闭包的 `replace_all`
/// 重写。
fn sort_skills_block(s: &mut String, re: &regex::Regex) -> usize {
    let mut n = 0;
    let replaced = re.replace_all(s, |caps: &regex::Captures| {
        let header = caps.get(1).map_or("", |m| m.as_str());
        let entries_text = caps.get(2).map_or("", |m| m.as_str());
        let footer = caps.get(3).map_or("", |m| m.as_str());

        let entries = split_on_newline_dash(entries_text);
        let mut sorted: Vec<&str> = entries.clone();
        sorted.sort_unstable();
        if entries == sorted {
            // 已排序：原样返回原始文本，使替换成为逐字节的空操作。
            return caps.get(0).map_or_default(|m| m.as_str().to_string());
        }
        n += 1;
        format!("{}{}{}", header, sorted.join("\n"), footer)
    });
    if n > 0 {
        *s = replaced.into_owned();
    }
    n
}

/// 对 `s` 中每个延迟工具块的条目进行排序（内联匹配，所有出现位置）。
fn sort_deferred_block(s: &mut String, re: &regex::Regex) -> usize {
    let mut n = 0;
    let replaced = re.replace_all(s, |caps: &regex::Captures| {
        let header = caps.get(1).map_or("", |m| m.as_str());
        let tools_list = caps.get(2).map_or("", |m| m.as_str());
        let footer = caps.get(3).map_or("", |m| m.as_str());

        let mut tools: Vec<&str> = tools_list
            .split('\n')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect();
        let original = tools.clone();
        tools.sort_unstable();
        if tools == original {
            return caps.get(0).map_or_default(|m| m.as_str().to_string());
        }
        n += 1;
        format!("{}{}{}", header, tools.join("\n"), footer)
    });
    if n > 0 {
        *s = replaced.into_owned();
    }
    n
}

/// 在紧跟 `- ` 的 `\n`（列表项的开头）处切分 `text`，并在每一段上保留 `- `
/// 前缀。复刻 cccf 的 `split(/\n(?=- )/)`，但不使用正则前瞻（Rust regex 不支持
/// lookaround）。
fn split_on_newline_dash(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\n' && bytes.get(i + 1) == Some(&b'-') && bytes.get(i + 2) == Some(&b' ') {
            out.push(&text[start..i]);
            start = i + 1;
            i += 1;
        }
        i += 1;
    }
    out.push(&text[start..]);
    out
}

/// 对 `role == "system"` 消息文本同时排序带 `<system-reminder>` 标签和无标签的列表块。
fn sort_system_text_with_untagged(
    s: &mut String,
    skills_re: &regex::Regex,
    deferred_re: &regex::Regex,
) -> usize {
    let mut n = sort_system_text(s, skills_re, deferred_re);
    if s.contains("The following skills are available") {
        n += sort_untagged_skills_blocks(s);
    }
    if s.contains("The following deferred tools are now available") {
        n += sort_untagged_deferred_blocks(s);
    }
    n
}

/// 查找文本中所有 `<system-reminder>` 区域的字节范围（未闭合块视为延伸至文末），
/// 供无标签排序跳过已被带标签路径处理的区域。
fn reminder_ranges(s: &str) -> Vec<(usize, usize)> {
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    let mut ranges = Vec::new();
    let mut cursor = 0;
    while let Some(rel_open) = s[cursor..].find(OPEN) {
        let start = cursor + rel_open;
        let after_open = start + OPEN.len();
        if let Some(rel_close) = s[after_open..].find(CLOSE) {
            let end = after_open + rel_close + CLOSE.len();
            ranges.push((start, end));
            cursor = end;
        } else {
            ranges.push((start, s.len()));
            break;
        }
    }
    ranges
}

fn inside_ranges(pos: usize, ranges: &[(usize, usize)]) -> bool {
    ranges.iter().any(|&(start, end)| pos >= start && pos < end)
}

/// 返回 `s` 中每一行的 `(byte_start, byte_end, slice)`（不含末尾 `\n`）。
fn line_spans(s: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let mut start = 0;
    for (idx, b) in s.bytes().enumerate() {
        if b == b'\n' {
            out.push((start, idx, &s[start..idx]));
            start = idx + 1;
        }
    }
    out.push((start, s.len(), &s[start..]));
    out
}

fn apply_replacements(s: &mut String, replacements: Vec<(usize, usize, String)>) -> usize {
    if replacements.is_empty() {
        return 0;
    }
    let count = replacements.len();
    let mut out = String::with_capacity(s.len());
    let mut cursor = 0;
    for (start, end, replacement) in replacements {
        out.push_str(&s[cursor..start]);
        out.push_str(&replacement);
        cursor = end;
    }
    out.push_str(&s[cursor..]);
    *s = out;
    count
}

/// 对 `role == "system"` 中无 `<system-reminder>` 标签的 skills 列表排序：
/// 仅收集紧随标题行（允许空行）的连续 `"- "` 条目及其缩进续行，遇空行、
/// `<system-reminder>` 或第一条非条目/非续行即止；少于 2 项或已有序则逐字节不动。
fn sort_untagged_skills_blocks(s: &mut String) -> usize {
    let ranges = reminder_ranges(s);
    let lines = line_spans(s);
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let (ls, _, line) = lines[i];
        if !line.starts_with("The following skills are available") || inside_ranges(ls, &ranges) {
            i += 1;
            continue;
        }
        i += 1;
        while i < lines.len() && lines[i].2.trim().is_empty() {
            i += 1;
        }
        if i >= lines.len() || inside_ranges(lines[i].0, &ranges) || !lines[i].2.starts_with("- ") {
            continue;
        }
        let entries_start = lines[i].0;
        let mut entries: Vec<(usize, usize)> = Vec::new();
        while i < lines.len() {
            let (es, ee, l) = lines[i];
            if inside_ranges(es, &ranges)
                || l.trim().is_empty()
                || l.starts_with("<system-reminder>")
                || l.starts_with("</system-reminder>")
            {
                break;
            }
            if l.starts_with("- ") {
                entries.push((es, ee));
            } else if (l.starts_with(' ') || l.starts_with('\t')) && !entries.is_empty() {
                entries.last_mut().expect("non-empty").1 = ee;
            } else {
                break;
            }
            i += 1;
        }
        if entries.len() < 2 {
            continue;
        }
        let orig: Vec<&str> = entries.iter().map(|&(a, b)| &s[a..b]).collect();
        let mut sorted = orig.clone();
        sorted.sort_unstable();
        if sorted != orig {
            let entries_end = entries.last().expect("len >= 2").1;
            replacements.push((entries_start, entries_end, sorted.join("\n")));
        }
    }

    apply_replacements(s, replacements)
}

fn is_untagged_deferred_item(line: &str) -> bool {
    if line.trim().is_empty()
        || line.starts_with("<system-reminder>")
        || line.starts_with("</system-reminder>")
    {
        return false;
    }
    line.starts_with("- ")
        || (!line.bytes().any(|b| b.is_ascii_whitespace())
            && !line.ends_with(':')
            && !line.ends_with('.'))
}

/// 对 `role == "system"` 中无 `<system-reminder>` 标签的 deferred tools 列表排序。
fn sort_untagged_deferred_blocks(s: &mut String) -> usize {
    let ranges = reminder_ranges(s);
    let lines = line_spans(s);
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let (ls, _, line) = lines[i];
        if !line.starts_with("The following deferred tools are now available")
            || inside_ranges(ls, &ranges)
        {
            i += 1;
            continue;
        }
        i += 1;
        while i < lines.len() && lines[i].2.trim().is_empty() {
            i += 1;
        }
        if i >= lines.len()
            || inside_ranges(lines[i].0, &ranges)
            || !is_untagged_deferred_item(lines[i].2)
        {
            continue;
        }
        let entries_start = lines[i].0;
        let mut entries: Vec<(usize, usize)> = Vec::new();
        while i < lines.len() {
            let (es, ee, l) = lines[i];
            if inside_ranges(es, &ranges) || !is_untagged_deferred_item(l) {
                break;
            }
            entries.push((es, ee));
            i += 1;
        }
        if entries.len() < 2 {
            continue;
        }
        let orig: Vec<&str> = entries.iter().map(|&(a, b)| &s[a..b]).collect();
        let mut sorted = orig.clone();
        sorted.sort_unstable();
        if sorted != orig {
            let entries_end = entries.last().expect("len >= 2").1;
            replacements.push((entries_start, entries_end, sorted.join("\n")));
        }
    }

    apply_replacements(s, replacements)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SKILLS_HEADER: &str =
        "<system-reminder>\nThe following skills are available for use with the Skill tool:\n";
    const SKILLS_FOOTER: &str = "\n</system-reminder>";

    fn skills_block(entries: &[&str]) -> String {
        SKILLS_HEADER.to_string() + &entries.join("\n") + SKILLS_FOOTER
    }

    /// 按 Claude Code 实际嵌入的样式包裹技能块：前面是身份文本，后面是其他
    /// 内容。这正是旧版锚定正则始终静默匹配不到的形状。
    fn embedded(entries: &[&str]) -> String {
        format!(
            "You are Claude Code. Today's date is 2026-07-21.\n\n{}\n\nOther stable trailing text.",
            skills_block(entries)
        )
    }

    // ── Anthropic ───────────────────────────────────────────────────────

    #[test]
    fn anthropic_sorts_deferred_block_in_system_array() {
        let header = "<system-reminder>\nThe following deferred tools are now available:\n";
        let footer = "\n</system-reminder>";
        let block = format!("{header}read_file\nwrite_file\nbash{footer}");
        let mut body = json!({
            "system": [{"type": "text", "text": block}],
            "messages": []
        });
        let n = stabilize_block_sort(&mut body, ApiKind::Anthropic);
        assert_eq!(n, 1);
        assert_eq!(
            body["system"][0]["text"].as_str().unwrap(),
            format!("{header}bash\nread_file\nwrite_file{footer}")
        );
    }

    #[test]
    fn untouched_system_text_remains_byte_equal() {
        let unsorted = skills_block(&["- z: Z.", "- a: A."]);
        for (name, kind, mut body) in [
            (
                "anthropic sorted",
                ApiKind::Anthropic,
                json!({"system": [{"type": "text", "text": skills_block(&[
                    "- a-skill: First.", "- b-skill: Second.", "- c-skill: Third."])}],
                    "messages": []}),
            ),
            (
                "anthropic non-listing",
                ApiKind::Anthropic,
                json!({"system": [{"type": "text", "text":
                    "<system-reminder>\nSome other reminder.\n</system-reminder>\n"}], "messages": []}),
            ),
            (
                "chat input_text",
                ApiKind::OpenAiChat,
                json!({"messages": [{"role": "system", "content": [
                    {"type": "input_text", "text": unsorted}]}]}),
            ),
            (
                "chat user untagged prose",
                ApiKind::OpenAiChat,
                json!({"messages": [{"role": "user", "content":
                    "The following skills are available for use with the Skill tool:\n- z: Z.\n- a: A."}]}),
            ),
            (
                "responses user untagged prose",
                ApiKind::OpenAiResponses,
                json!({"instructions": null, "input": [
                    {"role": "user", "content":
                        "The following skills are available for use with the Skill tool:\n- z: Z.\n- a: A."}]}),
            ),
            (
                "anthropic unclosed block",
                ApiKind::Anthropic,
                json!({"system": [{"type": "text", "text":
                    format!("{SKILLS_HEADER}- z: Z.\n- a: A.")}], "messages": []}),
            ),
        ] {
            let before = serde_json::to_vec(&body).unwrap();
            assert_eq!(stabilize_block_sort(&mut body, kind), 0, "{name}");
            assert_eq!(serde_json::to_vec(&body).unwrap(), before, "{name}");
        }
    }

    #[test]
    fn sorted_system_text_at_each_protocol_path() {
        let unsorted = skills_block(&["- z: Z.", "- a: A."]);
        let sorted = skills_block(&["- a: A.", "- z: Z."]);
        for (name, kind, mut body, path, expected) in [
            (
                "anthropic system string",
                ApiKind::Anthropic,
                json!({"system": skills_block(&["- z-skill: Z.", "- a-skill: A."]), "messages": []}),
                "/system",
                skills_block(&["- a-skill: A.", "- z-skill: Z."]),
            ),
            (
                "chat system string",
                ApiKind::OpenAiChat,
                json!({"messages": [
                    {"role": "system", "content": unsorted},
                    {"role": "user", "content": "hi"}]}),
                "/messages/0/content",
                sorted.clone(),
            ),
            (
                "chat developer text",
                ApiKind::OpenAiChat,
                json!({"messages": [{"role": "developer", "content": [
                    {"type": "text", "text": unsorted}]}]}),
                "/messages/0/content/0/text",
                sorted.clone(),
            ),
            (
                "responses instructions",
                ApiKind::OpenAiResponses,
                json!({"instructions": unsorted, "input": []}),
                "/instructions",
                sorted.clone(),
            ),
            (
                "responses input system",
                ApiKind::OpenAiResponses,
                json!({"instructions": null, "input": [
                    {"role": "system", "content": unsorted},
                    {"role": "user", "content": "hi"}]}),
                "/input/0/content",
                sorted.clone(),
            ),
            (
                "responses input_text",
                ApiKind::OpenAiResponses,
                json!({"instructions": "", "input": [{"type": "message", "role": "developer", "content": [
                    {"type": "input_text", "text": unsorted}]}]}),
                "/input/0/content/0/text",
                sorted.clone(),
            ),
            (
                "responses output_text",
                ApiKind::OpenAiResponses,
                json!({"instructions": "", "input": [{"type": "message", "role": "developer", "content": [
                    {"type": "output_text", "text": unsorted}]}]}),
                "/input/0/content/0/text",
                sorted,
            ),
        ] {
            assert_eq!(stabilize_block_sort(&mut body, kind), 1, "{name}");
            assert_eq!(
                body.pointer(path).and_then(Value::as_str),
                Some(expected.as_str()),
                "{name}"
            );
        }
    }

    #[test]
    fn anthropic_multiple_blocks_each_sorted() {
        let mut body = json!({
            "system": [
                {"type": "text", "text": skills_block(&["- z: Z.", "- a: A."])},
                {"type": "text", "text": "plain system text"},
                {"type": "text", "text": skills_block(&["- m: M.", "- b: B."])}
            ],
            "messages": []
        });
        let n = stabilize_block_sort(&mut body, ApiKind::Anthropic);
        assert_eq!(n, 2);
        assert_eq!(
            body["system"][0]["text"].as_str().unwrap(),
            skills_block(&["- a: A.", "- z: Z."])
        );
        assert_eq!(
            body["system"][2]["text"].as_str().unwrap(),
            skills_block(&["- b: B.", "- m: M."])
        );
    }

    #[test]
    fn anthropic_idempotent() {
        let mut body = json!({
            "system": [{"type": "text", "text": skills_block(&["- z: Z.", "- a: A."])}],
            "messages": []
        });
        stabilize_block_sort(&mut body, ApiKind::Anthropic);
        let after_first = serde_json::to_vec(&body).unwrap();
        let n = stabilize_block_sort(&mut body, ApiKind::Anthropic);
        assert_eq!(n, 0);
        let after_second = serde_json::to_vec(&body).unwrap();
        assert_eq!(after_first, after_second);
    }

    // ── 回归：块嵌入在字符串中间（生产环境 bug） ─────────────────

    #[test]
    fn anthropic_skills_block_embedded_in_larger_system_is_sorted() {
        let mut body = json!({
            "system": embedded(&["- z: Z.", "- a: A.", "- m: M."]),
            "messages": []
        });
        let n = stabilize_block_sort(&mut body, ApiKind::Anthropic);
        assert_eq!(n, 1, "embedded skills block must be sorted");
        let out = body["system"].as_str().unwrap();
        assert!(out.contains("- a: A.\n- m: M.\n- z: Z."));
        assert!(out.starts_with("You are Claude Code."));
        assert!(out.ends_with("Other stable trailing text."));
    }

    #[test]
    fn anthropic_skills_block_embedded_idempotent() {
        let mut body = json!({
            "system": embedded(&["- z: Z.", "- a: A."]),
            "messages": []
        });
        stabilize_block_sort(&mut body, ApiKind::Anthropic);
        let after_first = serde_json::to_vec(&body).unwrap();
        let n = stabilize_block_sort(&mut body, ApiKind::Anthropic);
        assert_eq!(n, 0);
        assert_eq!(serde_json::to_vec(&body).unwrap(), after_first);
    }

    #[test]
    fn anthropic_two_skills_blocks_in_one_string_both_sorted() {
        let text = format!(
            "intro\n\n{}\n\nmiddle\n\n{}\n\noutro",
            skills_block(&["- z: Z.", "- a: A."]),
            skills_block(&["- y: Y.", "- b: B."])
        );
        let mut body = json!({
            "system": text,
            "messages": []
        });
        let n = stabilize_block_sort(&mut body, ApiKind::Anthropic);
        assert_eq!(n, 2);
        let out = body["system"].as_str().unwrap();
        assert!(out.contains("- a: A.\n- z: Z."));
        assert!(out.contains("- b: B.\n- y: Y."));
    }

    #[test]
    fn deferred_block_embedded_is_sorted() {
        let text = "identity\n\n<system-reminder>\nThe following deferred tools are now available:\nread_file\nwrite_file\nbash\n</system-reminder>\n\ntrailing";
        let mut body = json!({
            "system": text,
            "messages": []
        });
        let n = stabilize_block_sort(&mut body, ApiKind::Anthropic);
        assert_eq!(n, 1);
        let out = body["system"].as_str().unwrap();
        assert!(out.contains("bash\nread_file\nwrite_file"));
        assert!(out.ends_with("trailing"));
    }

    // ── OpenAI Chat ─────────────────────────────────────────────────────

    // ── OpenAI Responses ───────────────────────────────────────────────

    #[test]
    fn anthropic_role_system_message_sorts_untagged_skills_and_stops_before_prose() {
        let text = concat!(
            "The following skills are available for use with the Skill tool:\n\n",
            "- z-skill: Z description\n  z continuation\n",
            "- a-skill: A description\n",
            "Ordinary paragraph right after list."
        );
        let mut body = json!({
            "messages": [{
                "role": "system",
                "content": [{"type": "text", "text": text, "cache_control": {"type": "ephemeral"}}]
            }]
        });
        assert_eq!(stabilize_block_sort(&mut body, ApiKind::Anthropic), 1);
        assert_eq!(
            body["messages"][0]["content"][0]["text"].as_str().unwrap(),
            concat!(
                "The following skills are available for use with the Skill tool:\n\n",
                "- a-skill: A description\n",
                "- z-skill: Z description\n  z continuation\n",
                "Ordinary paragraph right after list."
            )
        );
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        // 幂等
        let once = serde_json::to_vec(&body).unwrap();
        assert_eq!(stabilize_block_sort(&mut body, ApiKind::Anthropic), 0);
        assert_eq!(serde_json::to_vec(&body).unwrap(), once);
    }

    #[test]
    fn anthropic_role_system_untagged_single_item_and_deferred_list() {
        let mut single = json!({
            "messages": [{"role": "system", "content": "The following skills are available:\n- only: One.\nNext paragraph."}]
        });
        let before = serde_json::to_vec(&single).unwrap();
        assert_eq!(stabilize_block_sort(&mut single, ApiKind::Anthropic), 0);
        assert_eq!(serde_json::to_vec(&single).unwrap(), before);

        let mut deferred = json!({
            "messages": [{
                "role": "system",
                "content": "The following deferred tools are now available:\nwrite_file\nbash\nread_file\nUse ToolSearch before calling."
            }]
        });
        assert_eq!(stabilize_block_sort(&mut deferred, ApiKind::Anthropic), 1);
        assert_eq!(
            deferred["messages"][0]["content"].as_str().unwrap(),
            "The following deferred tools are now available:\nbash\nread_file\nwrite_file\nUse ToolSearch before calling."
        );
        assert_eq!(stabilize_block_sort(&mut deferred, ApiKind::Anthropic), 0);
    }

    #[test]
    fn anthropic_user_message_sorts_reminders_in_text_and_tool_result_only() {
        let unsorted = skills_block(&["- z: Z.", "- a: A."]);
        let sorted = skills_block(&["- a: A.", "- z: Z."]);
        let untagged_prose = "The following skills are available:\n- z: Z.\n- a: A.";
        let mut body = json!({
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": format!("prefix\n{unsorted}"), "cache_control": {"type": "ephemeral"}},
                    {"type": "text", "text": untagged_prose},
                    {"type": "tool_result", "tool_use_id": "t1", "content": format!("tool output\n{unsorted}\ntrailing")},
                    {"type": "tool_result", "tool_use_id": "t2", "content": [
                        {"type": "text", "text": unsorted},
                        {"type": "text", "text": untagged_prose}
                    ]}
                ]
            }]
        });
        assert_eq!(stabilize_block_sort(&mut body, ApiKind::Anthropic), 3);
        let blocks = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["text"], format!("prefix\n{sorted}"));
        assert_eq!(blocks[0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(blocks[1]["text"], untagged_prose);
        assert_eq!(
            blocks[2]["content"],
            format!("tool output\n{sorted}\ntrailing")
        );
        assert_eq!(blocks[3]["content"][0]["text"], sorted);
        assert_eq!(blocks[3]["content"][1]["text"], untagged_prose);
        // 幂等
        assert_eq!(stabilize_block_sort(&mut body, ApiKind::Anthropic), 0);
    }

    #[test]
    fn openai_user_messages_sort_inside_reminder_and_leave_ordinary_prose_untouched() {
        let unsorted = skills_block(&["- z: Z.", "- a: A."]);
        let sorted = skills_block(&["- a: A.", "- z: Z."]);
        let prose =
            "The following skills are available for use with the Skill tool:\n- z: Z.\n- a: A.";

        let mut chat = json!({
            "messages": [
                {"role": "user", "content": format!("{prose}\n\n{unsorted}")}
            ]
        });
        assert_eq!(stabilize_block_sort(&mut chat, ApiKind::OpenAiChat), 1);
        assert_eq!(
            chat["messages"][0]["content"],
            format!("{prose}\n\n{sorted}")
        );
        assert_eq!(stabilize_block_sort(&mut chat, ApiKind::OpenAiChat), 0);

        let mut resp = json!({
            "instructions": "",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": prose},
                    {"type": "input_text", "text": unsorted}
                ]
            }]
        });
        assert_eq!(stabilize_block_sort(&mut resp, ApiKind::OpenAiResponses), 1);
        assert_eq!(resp["input"][0]["content"][0]["text"], prose);
        assert_eq!(resp["input"][0]["content"][1]["text"], sorted);
        assert_eq!(stabilize_block_sort(&mut resp, ApiKind::OpenAiResponses), 0);
    }
}
