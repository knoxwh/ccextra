//! 客户端 dateline 指纹句归一化。
//!
//! 把 "Today's date is …" 指纹句还原为 ASCII 撇号 + 连字符日期
//! （对齐 CLIProxyAPI/sub2api `anthropicfp`，抹除 4 种撇号 × 2 种
//! 分隔符的 3 bit 隐写信号）。原占位符式剥离路径已下线并移除
//! （替换改变上游可见语义）。
//!
//! [`ApiKind`] 枚举选择 Anthropic 或 OpenAI 形态的遍历方式。

use serde_json::Value;

/// dateline 归一化的简化二值视图：Anthropic 一次遍历，所有 OpenAI 形态共享另一次。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiKind {
    Anthropic,
    OpenAi,
}

impl std::fmt::Display for ApiKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiKind::Anthropic => write!(f, "anthropic"),
            ApiKind::OpenAi => write!(f, "openai"),
        }
    }
}

/// 客户端 dateline 归一化（对齐 CLIProxyAPI/sub2api `anthropicfp`）。
///
/// 部分类 CC 客户端检测到非官方 base URL 时，会往
/// `Today's date is YYYY-MM-DD.` 这一句注入隐写信号：4 种撇号码点
/// （ASCII `'`、`’` U+2019、`ʼ` U+02BC、`ʹ` U+02B9）× 2 种分隔符
/// （`-`/`/`）。本函数把命中句整段还原为 ASCII 撇号 + 连字符形式；
/// 其余文本（用户 prose、tool_result、代码块）一字不动。
///
/// 作用域（对齐真实客户端放置位置）：
/// - Anthropic：`system`（字符串或 text 块）及 `messages[].role == "system"` 全量；
///   其余角色（`user`/`assistant`）的 text 仅扫 `<system-reminder>` 块内
/// - OpenAI：`instructions` 及 `messages[]`/`input[]` 中 `role in (system, developer)`
///   全量；其余角色（`user`/`assistant`）仅扫 `<system-reminder>` 块内；tools 不扫
///
/// 已规范的句子原样保留（identity）。返回发生改写的文本块个数
/// （单块内命中多句计 1）。
pub fn normalize_client_dateline(body: &mut Value, kind: ApiKind) -> usize {
    match kind {
        ApiKind::Anthropic => normalize_dateline_anthropic(body),
        ApiKind::OpenAi => normalize_dateline_openai(body),
    }
}

fn normalize_dateline_anthropic(body: &mut Value) -> usize {
    let mut count = 0;
    if let Some(system) = body.get_mut("system") {
        match system {
            Value::String(s) => count += normalize_dateline_text(s, false),
            Value::Array(blocks) => {
                for block in blocks.iter_mut() {
                    if let Some(Value::String(text)) = block.get_mut("text") {
                        count += normalize_dateline_text(text, false);
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(Value::Array(messages)) = body.get_mut("messages") {
        for message in messages.iter_mut() {
            let reminder_scoped = message.get("role").and_then(Value::as_str) != Some("system");
            if let Some(content) = message.get_mut("content") {
                count += normalize_dateline_message_content(content, reminder_scoped);
            }
        }
    }
    count
}

fn normalize_dateline_openai(body: &mut Value) -> usize {
    let mut count = 0;

    if let Some(Value::String(instructions)) = body.get_mut("instructions") {
        count += normalize_dateline_text(instructions, false);
    }

    for key in ["messages", "input"] {
        if let Some(Value::Array(items)) = body.get_mut(key) {
            for item in items.iter_mut() {
                let reminder_scoped = !matches!(
                    item.get("role").and_then(Value::as_str),
                    Some("system" | "developer")
                );
                if let Some(content) = item.get_mut("content") {
                    count += normalize_dateline_message_content(content, reminder_scoped);
                }
            }
        }
    }
    count
}

/// 单条消息 content：字符串或块数组。按 `reminder_scoped` 决定全量或仅 reminder 内扫描。
fn normalize_dateline_message_content(content: &mut Value, reminder_scoped: bool) -> usize {
    match content {
        Value::String(s) => normalize_dateline_text(s, reminder_scoped),
        Value::Array(blocks) => blocks
            .iter_mut()
            .filter_map(|block| block.get_mut("text"))
            .map(|text| normalize_dateline_message_content(text, reminder_scoped))
            .sum(),
        _ => 0,
    }
}

const DATELINE_PREFIX_ASCII: &[u8] = b"Today";
const REMINDER_OPEN: &str = "<system-reminder>";
const REMINDER_CLOSE: &str = "</system-reminder>";

/// 撇号码点：ASCII + 三种 Unicode 变体（隐写信号）。
/// 变体为多字节 UTF-8，长度 1/2/3 字节，按字节序从长到短排列避免前缀吞并。
const DATELINE_APOSTROPHES: &[&str] = &["\u{2019}", "\u{02BC}", "\u{02B9}", "'"];

/// 在 `pos` 处解析 dateline 尾部：撇号 + "s date is YYYY?MM?DD."。
/// 两分隔符必须一致。命中时返回 (句末偏移, 规范形式)。
fn parse_dateline_at(seg: &str, bytes: &[u8], pos: usize) -> Option<(usize, String)> {
    let mut apo_end = pos;
    let mut matched = false;
    for candidate in DATELINE_APOSTROPHES {
        if bytes[pos..].starts_with(candidate.as_bytes()) {
            matched = true;
            apo_end = pos + candidate.len();
            break;
        }
    }
    if !matched {
        return None;
    }
    if !bytes[apo_end..].starts_with(b"s date is ") {
        return None;
    }
    let date_start = apo_end + b"s date is ".len();
    if date_start + 11 > bytes.len() {
        return None;
    }
    // YYYY S MM S DD . （两分隔符一致）
    let w = &bytes[date_start..date_start + 11];
    let digit = |i: usize| w[i].is_ascii_digit();
    if !(digit(0) && digit(1) && digit(2) && digit(3)) {
        return None;
    }
    let sep = w[4];
    if sep != b'-' && sep != b'/' {
        return None;
    }
    if !(digit(5) && digit(6)) || w[7] != sep || !(digit(8) && digit(9)) || w[10] != b'.' {
        return None;
    }
    let year = &seg[date_start..date_start + 4];
    let month = &seg[date_start + 5..date_start + 7];
    let day = &seg[date_start + 8..date_start + 10];
    // 规范形式恒用 ASCII 撇号 + 连字符（对齐 sub2api canonicalize）
    Some((
        date_start + 11,
        format!("Today's date is {year}-{month}-{day}."),
    ))
}

/// 在 `from` 起的字节偏移之后查找子串，返回绝对字节下标。
fn find_sub(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || from >= hay.len() {
        return None;
    }
    hay[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// 在字符串内改写全部指纹 dateline 句。
///
/// `reminder_scoped_only` 为 true 时只处理 `<system-reminder>` 块内的子串
/// （messages 内容用），false 时全量（system/instructions 用）。
fn normalize_dateline_text(s: &mut String, reminder_scoped_only: bool) -> usize {
    // 门控:改写必命中 "Today" 前缀(DATELINE_PREFIX_ASCII),无该子串语义等价
    // 直接返回,免长文本块每请求全量克隆+重拼。
    if !s.contains("Today") {
        return 0;
    }
    let hay = s.clone();
    let mut regions: Vec<(usize, usize)> = Vec::new();
    if reminder_scoped_only {
        let bytes = hay.as_bytes();
        let mut cursor = 0usize;
        while let Some(rel) = find_sub(bytes, cursor, REMINDER_OPEN.as_bytes()) {
            let start = rel + REMINDER_OPEN.len();
            let end_rel = find_sub(bytes, start, REMINDER_CLOSE.as_bytes());
            let end = end_rel.unwrap_or(hay.len()).min(hay.len());
            cursor = end.min(hay.len());
            regions.push((start, end));
            if end >= hay.len() {
                break;
            }
        }
    } else {
        regions.push((0, hay.len()));
    }

    let mut changed = false;
    let mut out = String::with_capacity(hay.len());
    let mut last = 0usize;
    for (start, end) in regions {
        out.push_str(&hay[last..start]);
        let (seg, seg_changed) = rewrite_datelines(&hay[start..end]);
        out.push_str(&seg);
        changed |= seg_changed;
        last = end;
    }
    out.push_str(&hay[last..]);
    if !changed {
        return 0;
    }
    *s = out;
    1
}

/// 扫描一段文本，把每个指纹 dateline 句还原为规范形式。
/// 返回 (新文本, 是否有改写)；已规范的句子原样拼回。
fn rewrite_datelines(seg: &str) -> (String, bool) {
    let bytes = seg.as_bytes();
    let mut pieces: Vec<(usize, usize, String)> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if !bytes[i..].starts_with(DATELINE_PREFIX_ASCII) {
            i += 1;
            continue;
        }
        i += DATELINE_PREFIX_ASCII.len();
        if let Some((whole_end, canonical)) = parse_dateline_at(seg, bytes, i) {
            let whole_start = i - DATELINE_PREFIX_ASCII.len();
            if seg[whole_start..whole_end] != canonical {
                pieces.push((whole_start, whole_end, canonical));
            }
            i = whole_end;
            continue;
        }
        i += 1;
    }

    if pieces.is_empty() {
        return (seg.to_string(), false);
    }
    let mut out = String::with_capacity(seg.len());
    let mut last = 0usize;
    for (start, end, replacement) in pieces {
        out.push_str(&seg[last..start]);
        out.push_str(&replacement);
        last = end;
    }
    out.push_str(&seg[last..]);
    (out, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dateline_ascii_separators_and_unrelated_prose() {
        for (text, replacement) in [
            ("Today's date is 2026-07-01.", None),
            (
                "Today's date is 2026/07/01.",
                Some("Today's date is 2026-07-01."),
            ),
            ("Today's date is 2026-07/01.", None),
            (
                "Today is foo. His date is 2026-06-30. Log at 2026/06/13.",
                None,
            ),
        ] {
            let mut body = json!({"system": text, "messages": []});
            let snapshot = body.clone();
            let count = normalize_client_dateline(&mut body, ApiKind::Anthropic);
            assert_eq!(count, usize::from(replacement.is_some()), "{text}");
            assert_eq!(body["system"], replacement.unwrap_or(text), "{text}");
            if replacement.is_none() {
                assert_eq!(body, snapshot, "{text}");
            }
        }
    }

    #[test]
    fn dateline_unicode_apostrophes_normalized() {
        for (name, apo) in [
            ("u2019", '\u{2019}'),
            ("u02bc", '\u{02BC}'),
            ("u02b9", '\u{02B9}'),
        ] {
            let mut body = json!({
                "system": format!("Today{}s date is 2026-07-01.", apo),
                "messages": [],
            });
            let count = normalize_client_dateline(&mut body, ApiKind::Anthropic);
            assert_eq!(count, 1, "{name} variant should be rewritten");
            assert_eq!(
                body.get("system").unwrap().as_str().unwrap(),
                "Today's date is 2026-07-01.",
                "{name} should become ASCII apostrophe"
            );
        }
    }

    #[test]
    fn dateline_idempotent() {
        let mut body = json!({
            "system": [{"type": "text", "text": "Today\u{2019}s date is 2026/07/01."}],
            "messages": [],
        });
        let count1 = normalize_client_dateline(&mut body, ApiKind::Anthropic);
        let snapshot = body.clone();
        let count2 = normalize_client_dateline(&mut body, ApiKind::Anthropic);
        assert_eq!(count1, 1);
        assert_eq!(count2, 0);
        assert_eq!(body, snapshot, "must be idempotent");
    }

    #[test]
    fn dateline_messages_only_inside_reminder() {
        // CC 第 2 轮起 dateline 挪进 <system-reminder>;标签外的 prose 不动
        let mut body = json!({
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "free prose Today\u{2019}s date is 2026/07/01. untouched"},
                    {"type": "text", "text": "<system-reminder>Today\u{2019}s date is 2026/07/01.</system-reminder>"}
                ]}
            ],
        });
        let count = normalize_client_dateline(&mut body, ApiKind::Anthropic);
        assert_eq!(count, 1, "only the reminder-scoped sentence");
        assert!(
            body["messages"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Today\u{2019}s date is 2026/07/01."),
            "outside reminder must stay untouched"
        );
        assert_eq!(
            body["messages"][0]["content"][1]["text"],
            "<system-reminder>Today's date is 2026-07-01.</system-reminder>"
        );
    }

    #[test]
    fn dateline_tools_not_scanned() {
        // 工具定义不在作用域(sub2api 同)
        let mut body = json!({
            "system": "Today's date is 2026/07/01.",
            "tools": [{
                "name": "t",
                "description": "Today's date is 2026/07/01."
            }],
        });
        let count = normalize_client_dateline(&mut body, ApiKind::Anthropic);
        assert_eq!(count, 1);
        assert!(
            body["tools"][0]["description"]
                .as_str()
                .unwrap()
                .contains("2026/07/01"),
            "tools must not be touched"
        );
    }

    #[test]
    fn dateline_openai_instructions_and_roles() {
        let mut body = json!({
            "instructions": "Today's date is 2026/05/01.",
            "input": [
                {"role": "developer", "content": [{"type": "text", "text": "<system-reminder>Today\u{2019}s date is 2026/04/30.</system-reminder>"}]},
                {"role": "user", "content": "Today\u{2019}s date is 2026/03/04. outside"}
            ],
        });
        let count = normalize_client_dateline(&mut body, ApiKind::OpenAi);
        assert_eq!(count, 2, "instructions + reminder block only");
        assert_eq!(body["instructions"], "Today's date is 2026-05-01.");
        assert_eq!(
            body["input"][0]["content"][0]["text"],
            "<system-reminder>Today's date is 2026-04-30.</system-reminder>"
        );
        assert!(
            body["input"][1]["content"]
                .as_str()
                .unwrap()
                .contains("2026/03/04"),
            "user content outside reminder stays"
        );
    }

    /// 门控回归:不含 "Today" 的文本零改写、body 不变
    #[test]
    fn dateline_gate_skips_text_without_today() {
        let mut body = json!({
            "system": "plain prose without the trigger word",
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "hello world"}]}
            ]
        });
        let before = body.clone();
        assert_eq!(normalize_client_dateline(&mut body, ApiKind::Anthropic), 0);
        assert_eq!(body, before);
    }

    #[test]
    fn normalizes_system_and_developer_messages_without_reminder_tags() {
        // 1) Anthropic messages[] role=system（字符串与 text 块）全量归一化，user reminder 外不动
        let mut anth = json!({
            "messages": [
                {"role": "system", "content": "Today\u{2019}s date is 2026/12/21."},
                {"role": "system", "content": [{"type": "text", "text": "Today\u{02BC}s date is 2026/12/21."}]},
                {"role": "user", "content": "Today\u{2019}s date is 2026/12/21."}
            ]
        });
        assert_eq!(normalize_client_dateline(&mut anth, ApiKind::Anthropic), 2);
        assert_eq!(
            anth["messages"][0]["content"],
            "Today's date is 2026-12-21."
        );
        assert_eq!(
            anth["messages"][1]["content"][0]["text"],
            "Today's date is 2026-12-21."
        );
        assert_eq!(
            anth["messages"][2]["content"],
            "Today\u{2019}s date is 2026/12/21."
        );

        // 2) OpenAI Chat messages[] role=system / developer 全量归一化，user reminder 外不动
        let mut chat = json!({
            "messages": [
                {"role": "system", "content": "Today\u{2019}s date is 2026/12/21."},
                {"role": "developer", "content": [{"type": "text", "text": "Today\u{02B9}s date is 2026/12/21."}]},
                {"role": "user", "content": "Today\u{2019}s date is 2026/12/21."}
            ]
        });
        assert_eq!(normalize_client_dateline(&mut chat, ApiKind::OpenAi), 2);
        assert_eq!(
            chat["messages"][0]["content"],
            "Today's date is 2026-12-21."
        );
        assert_eq!(
            chat["messages"][1]["content"][0]["text"],
            "Today's date is 2026-12-21."
        );
        assert_eq!(
            chat["messages"][2]["content"],
            "Today\u{2019}s date is 2026/12/21."
        );

        // 3) OpenAI Responses input[] role=developer 全量归一化，user reminder 外不动
        let mut resp = json!({
            "instructions": "Today\u{2019}s date is 2026/12/21.",
            "input": [
                {"role": "developer", "content": [{"type": "input_text", "text": "Today\u{2019}s date is 2026/12/21."}]},
                {"role": "user", "content": "Today\u{2019}s date is 2026/12/21."}
            ]
        });
        assert_eq!(normalize_client_dateline(&mut resp, ApiKind::OpenAi), 2);
        assert_eq!(resp["instructions"], "Today's date is 2026-12-21.");
        assert_eq!(
            resp["input"][0]["content"][0]["text"],
            "Today's date is 2026-12-21."
        );
        assert_eq!(
            resp["input"][1]["content"],
            "Today\u{2019}s date is 2026/12/21."
        );
    }
}
