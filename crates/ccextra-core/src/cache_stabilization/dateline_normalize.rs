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

const DATELINE_PREFIX: &str = "Today";
const REMINDER_OPEN: &str = "<system-reminder>";
const REMINDER_CLOSE: &str = "</system-reminder>";

/// 撇号码点：ASCII + 三种 Unicode 变体（隐写信号）。
/// 变体为多字节 UTF-8，长度 1/2/3 字节，按字节序从长到短排列避免前缀吞并。
const DATELINE_APOSTROPHES: &[&str] = &["\u{2019}", "\u{02BC}", "\u{02B9}", "'"];

#[derive(Clone, Copy)]
struct DatelineMatch {
    /// 句末偏移（紧随末尾 `.` 之后）。
    end: usize,
    /// `YYYY?MM?DD.` 的起始字节偏移。
    date_start: usize,
    /// 非 ASCII 撇号或非 `-` 分隔符时为 true。
    needs_rewrite: bool,
}

/// 在 `pos` 处解析 dateline 尾部：撇号 + "s date is YYYY?MM?DD."。
/// 两分隔符必须一致。命中时只返回偏移与是否需要改写（零分配）。
fn parse_dateline_at(bytes: &[u8], pos: usize) -> Option<DatelineMatch> {
    let mut apo_end = pos;
    let mut is_ascii_apo = false;
    let mut matched = false;
    for candidate in DATELINE_APOSTROPHES {
        if bytes[pos..].starts_with(candidate.as_bytes()) {
            matched = true;
            is_ascii_apo = candidate.as_bytes() == b"'";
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
    Some(DatelineMatch {
        end: date_start + 11,
        date_start,
        needs_rewrite: !is_ascii_apo || sep != b'-',
    })
}

/// 在 `s[start..end]` 内扫描指纹 dateline 句，仅在确实需要改写时懒分配输出缓冲。
fn scan_dateline_region(
    s: &str,
    start: usize,
    end: usize,
    out: &mut Option<String>,
    last: &mut usize,
) {
    let bytes = &s.as_bytes()[..end];
    let mut i = start;
    while i < end {
        let Some(rel) = s[i..end].find(DATELINE_PREFIX) else {
            break;
        };
        let whole_start = i + rel;
        let after_prefix = whole_start + DATELINE_PREFIX.len();
        if let Some(m) = parse_dateline_at(bytes, after_prefix) {
            if m.needs_rewrite {
                let buf = out.get_or_insert_with(|| String::with_capacity(s.len()));
                buf.push_str(&s[*last..whole_start]);
                // 规范形式恒用 ASCII 撇号 + 连字符（对齐 sub2api canonicalize）
                buf.push_str("Today's date is ");
                buf.push_str(&s[m.date_start..m.date_start + 4]);
                buf.push('-');
                buf.push_str(&s[m.date_start + 5..m.date_start + 7]);
                buf.push('-');
                buf.push_str(&s[m.date_start + 8..m.date_start + 10]);
                buf.push('.');
                *last = m.end;
            }
            i = m.end;
        } else {
            // "Today" 无自重叠，直接跳过前缀即可，不会漏掉紧随其后的 "Today..."
            i = after_prefix;
        }
    }
}

/// 在字符串内改写全部指纹 dateline 句。
///
/// `reminder_scoped_only` 为 true 时只处理 `<system-reminder>` 块内的子串
/// （messages 内容用），false 时全量（system/instructions 用）。
///
/// 快路径：只读扫描，全部句子已是规范形式（ASCII 撇号 + `-` 分隔符）时
/// 零堆分配直接返回 0。
fn normalize_dateline_text(s: &mut String, reminder_scoped_only: bool) -> usize {
    if !s.contains(DATELINE_PREFIX) {
        return 0;
    }

    let mut out: Option<String> = None;
    let mut last = 0usize;

    if reminder_scoped_only {
        let mut cursor = 0usize;
        while let Some(rel) = s[cursor..].find(REMINDER_OPEN) {
            let start = cursor + rel + REMINDER_OPEN.len();
            let end = s[start..]
                .find(REMINDER_CLOSE)
                .map(|r| start + r)
                .unwrap_or(s.len());
            scan_dateline_region(s, start, end, &mut out, &mut last);
            cursor = end;
            if end >= s.len() {
                break;
            }
        }
    } else {
        scan_dateline_region(s, 0, s.len(), &mut out, &mut last);
    }

    let Some(mut buf) = out else {
        return 0;
    };
    buf.push_str(&s[last..]);
    *s = buf;
    1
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

    #[test]
    fn dateline_fast_path_handles_canonical_mixed_and_boundary_cases() {
        // 已规范文本返回 0 且字节完全不变
        let mut canonical = json!({
            "system": "Prefix. Today's date is 2026-12-22. Suffix.",
            "messages": [
                {"role": "user", "content": "<system-reminder>Today's date is 2026-12-22.</system-reminder>"}
            ]
        });
        let snap = canonical.clone();
        assert_eq!(
            normalize_client_dateline(&mut canonical, ApiKind::Anthropic),
            0
        );
        assert_eq!(canonical, snap);

        // 混合：先规范后非规范 + 紧邻重复 Today 前缀 + 多 reminder 块
        let mut mixed = json!({
            "system": "Today's date is 2026-01-01. TodayToday\u{2019}s date is 2026/01/02.",
            "messages": [
                {
                    "role": "user",
                    "content": "Today\u{2019}s date is 2026/01/03.<system-reminder>Today's date is 2026-01-04.</system-reminder><system-reminder>Today\u{02BC}s date is 2026/01/05.</system-reminder>"
                }
            ]
        });
        assert_eq!(normalize_client_dateline(&mut mixed, ApiKind::Anthropic), 2);
        assert_eq!(
            mixed["system"],
            "Today's date is 2026-01-01. TodayToday's date is 2026-01-02."
        );
        assert_eq!(
            mixed["messages"][0]["content"],
            "Today\u{2019}s date is 2026/01/03.<system-reminder>Today's date is 2026-01-04.</system-reminder><system-reminder>Today's date is 2026-01-05.</system-reminder>"
        );
    }
}
