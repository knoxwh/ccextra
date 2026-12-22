use serde_json::Value;

use crate::convert::{is_ignorable_system_text, strip_attribution_line};

/// 为非 Claude 上游清洗 Claude Code 2.1.354 system / role=system 提示词
/// （保留核心工作区与会话上下文，剥离 Claude 身份、产品目录、Output Style 触发段与 agent 列表）。
///
/// **保留**（白名单 + 未分类段落）：
/// - `# Memory` — 持久化内存路径与 schema（围栏代码块内容不切段）
/// - `# Environment` — 工作目录 / OS / shell / git 状态（若顶层 `# Environment` 下全部行被剥离则自动裁剪空标题）
/// - `# Language` — 输出语言与正字法要求
/// - `# Harness` — 工具使用、权限模式（仅剥离其中的 Claude 身份行）
/// - `# Session-specific guidance` — 会话级指令
/// - `# MCP Server Instructions` — MCP 工具说明
/// - skills / hooks / `Today's date` / CLAUDE.md / 用户自定义无标题文本
///
/// **丢弃**（针对 CC 2.1.354，不兼容老版 XML 标签）：
/// - `# Output Style:` / `# Concise Style Active` 及其子标题（`##` 等）
/// - `Available agent types ...:` 列表块（遇空行后新段落或 Markdown 标题即安全终止，不误删后续 skills/hooks/日期）
/// - 独立行黑名单：Claude Fable/Mythos 身份声明、Claude 5 模型目录、CLI/Fast mode 产品说明、
///   安全预评估触发器、Output Style 悬空导语与 per-turn reminder
///
/// OpenAI-Chat / Passthrough 调用别名（功能相同）。
pub fn strip_claude_system_for_chat(system: &str) -> String {
    strip_claude_system_for_gpt(system)
}

/// 解析 CommonMark ATX 标题层级（1..=6），要求 `#` 后为空白或行尾（避免误伤 `#hashtag` / `#define`）。
fn markdown_heading_level(trimmed: &str) -> Option<usize> {
    let bytes = trimmed.as_bytes();
    let level = bytes.iter().take_while(|&&b| b == b'#').count();
    if level == 0 || level > 6 {
        return None;
    }
    match bytes.get(level) {
        None | Some(b' ') | Some(b'\t') => Some(level),
        _ => None,
    }
}

/// 解析 CommonMark 围栏代码块起始行（至少 3 个反引号或波浪号）。
fn parse_code_fence(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b == first as u8).count();
    if len < 3 {
        return None;
    }
    // CommonMark: 反引号围栏的 info string 不能再包含反引号
    if first == '`' && trimmed[len..].contains('`') {
        return None;
    }
    Some((first, len))
}

/// 判断是否为围栏代码块闭合行（仅含同字符且数量 >= 开启长度）。
fn is_closing_code_fence(trimmed: &str, fence_char: char, min_len: usize) -> bool {
    let len = trimmed
        .bytes()
        .take_while(|&b| b == fence_char as u8)
        .count();
    len >= min_len && trimmed[len..].trim().is_empty()
}

/// 判断是否为 `Available agent types` 列表标题行（仅匹配冒号结尾的列表头，避免误伤正文引用句）。
fn is_agent_list_header(trimmed: &str) -> bool {
    trimmed.starts_with("Available agent types") && trimmed.ends_with(':')
}

/// 判断段落是否仅剩 Markdown 标题行（无任何正文行），用于裁剪被行级规则清空后的悬空空标题。
fn is_heading_only_section(section: &str) -> bool {
    let mut saw_heading = false;
    for line in section.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if markdown_heading_level(t).is_some() {
            saw_heading = true;
        } else {
            return false;
        }
    }
    saw_heading
}

/// 内部实现（GPT/Grok/Chat/Passthrough 共用）
pub(crate) fn strip_claude_system_for_gpt(system: &str) -> String {
    // 先剥前导计费归属行：归属行与指令同块时保留剩余指令（对齐 sub2api be4a4990）
    let system = strip_attribution_line(system);
    let mut retained_sections: Vec<String> = Vec::new();
    let mut current_section = String::new();
    let mut stripped_any_line = false;
    let mut in_code_fence: Option<(char, usize)> = None;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SectionState {
        Retain,
        Discard { level: usize },
        DiscardAgentList { seen_item: bool, seen_blank: bool },
        Unknown,
    }

    let mut state = SectionState::Unknown;

    // 白名单 Markdown header 前缀（CC 2.1.354）
    const RETAIN_HEADERS: &[&str] = &[
        "# Memory",
        "# Environment",
        "# Language",
        "# Harness",
        "# Session-specific guidance",
        "# MCP Server Instructions",
    ];

    // 黑名单 Markdown header 前缀（CC 2.1.354）
    const DISCARD_HEADERS: &[&str] = &["# Output Style:", "# Concise Style Active"];

    // 黑名单独立行模式（整行匹配，不依赖段落结构；CC 2.1.354）
    const DISCARD_LINE_PATTERNS: &[&str] = &[
        "IMPORTANT: Assist with authorized security testing",
        "Claude Code is available as a CLI",
        "Fast mode for Claude Code ",
        "This iteration of Claude is",
        "The most recent Claude models are",
        "You are an interactive agent that helps users according to your \"Output Style\"",
        "output style is active.",
    ];

    let flush_section = |retained: &mut Vec<String>, buf: &mut String, stripped: &mut bool| {
        let trimmed = buf.trim();
        if !trimmed.is_empty() && !(*stripped && is_heading_only_section(trimmed)) {
            retained.push(trimmed.to_string());
        }
        buf.clear();
        *stripped = false;
    };

    for line in system.lines() {
        let trimmed = line.trim();

        // 1. 围栏代码块状态跟踪：代码块内不触发标题切段、行黑名单或 agent 列表触发器
        if let Some((fc, flen)) = in_code_fence {
            if is_closing_code_fence(trimmed, fc, flen) {
                in_code_fence = None;
            }
            if !matches!(
                state,
                SectionState::Discard { .. } | SectionState::DiscardAgentList { .. }
            ) {
                current_section.push_str(line);
                current_section.push('\n');
            }
            continue;
        }
        if let Some(fence) = parse_code_fence(trimmed) {
            if let SectionState::DiscardAgentList {
                seen_item,
                seen_blank,
            } = state
                && (seen_item || seen_blank)
            {
                state = SectionState::Unknown;
            }
            in_code_fence = Some(fence);
            if !matches!(
                state,
                SectionState::Discard { .. } | SectionState::DiscardAgentList { .. }
            ) {
                current_section.push_str(line);
                current_section.push('\n');
            }
            continue;
        }

        // 2. Available agent types 列表丢弃状态：安全终止，避免吞掉后续 skills / hooks / 日期
        if let SectionState::DiscardAgentList {
            seen_item,
            seen_blank,
        } = state
        {
            if trimmed.is_empty() {
                state = SectionState::DiscardAgentList {
                    seen_item,
                    seen_blank: true,
                };
                continue;
            }
            if markdown_heading_level(trimmed).is_some() {
                state = SectionState::Unknown;
            } else if !seen_blank {
                if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
                    state = SectionState::DiscardAgentList {
                        seen_item: true,
                        seen_blank: false,
                    };
                    continue;
                }
                if line.starts_with(' ') || line.starts_with('\t') {
                    continue;
                }
                state = SectionState::Unknown;
            } else if !seen_item && (trimmed.starts_with("- ") || trimmed.starts_with("* ")) {
                state = SectionState::DiscardAgentList {
                    seen_item: true,
                    seen_blank: false,
                };
                continue;
            } else {
                state = SectionState::Unknown;
            }
        }

        // 3. Markdown 标题检测（含子标题层级：丢弃段内更深子标题保持丢弃）
        if let Some(lvl) = markdown_heading_level(trimmed) {
            if let SectionState::Discard { level: discard_lvl } = state {
                if lvl > discard_lvl {
                    continue;
                }
                if DISCARD_HEADERS.iter().any(|h| trimmed.starts_with(h)) {
                    state = SectionState::Discard { level: lvl };
                    continue;
                }
                state = if RETAIN_HEADERS.iter().any(|h| trimmed.starts_with(h)) {
                    SectionState::Retain
                } else {
                    SectionState::Unknown
                };
                current_section.push_str(line);
                current_section.push('\n');
                continue;
            }

            if DISCARD_HEADERS.iter().any(|h| trimmed.starts_with(h)) {
                flush_section(
                    &mut retained_sections,
                    &mut current_section,
                    &mut stripped_any_line,
                );
                state = SectionState::Discard { level: lvl };
                continue;
            }

            if lvl == 1 || RETAIN_HEADERS.iter().any(|h| trimmed.starts_with(h)) {
                flush_section(
                    &mut retained_sections,
                    &mut current_section,
                    &mut stripped_any_line,
                );
                state = if RETAIN_HEADERS.iter().any(|h| trimmed.starts_with(h)) {
                    SectionState::Retain
                } else {
                    SectionState::Unknown
                };
            }
            current_section.push_str(line);
            current_section.push('\n');
            continue;
        }

        // 丢弃段内普通行直接跳过
        if matches!(state, SectionState::Discard { .. }) {
            continue;
        }

        // 4. 独立行黑名单检测
        if DISCARD_LINE_PATTERNS.iter().any(|p| line.contains(p)) {
            stripped_any_line = true;
            continue;
        }

        // 5. Available agent types 列表头检测（先冲刷此前已保留内容）
        if is_agent_list_header(trimmed) {
            flush_section(
                &mut retained_sections,
                &mut current_section,
                &mut stripped_any_line,
            );
            state = SectionState::DiscardAgentList {
                seen_item: false,
                seen_blank: false,
            };
            continue;
        }

        current_section.push_str(line);
        current_section.push('\n');
    }

    if !matches!(
        state,
        SectionState::Discard { .. } | SectionState::DiscardAgentList { .. }
    ) {
        flush_section(
            &mut retained_sections,
            &mut current_section,
            &mut stripped_any_line,
        );
    }

    retained_sections.join("\n\n")
}

/// Claude Code loop 公共税(中文、工具卫生、通信)。
/// 宏展开成字面量供 `concat!` 使用(Rust `concat!` 不能吃 const 标识符)。
macro_rules! cc_loop_common {
    () => {
        "\
You are running as a coding agent inside Claude Code CLI on a user's computer.
Your operating environment is exactly: the scrubbed system instructions and CLAUDE.md in this request, the tools declared in this request, and tool results. Do not invent tools or capabilities that are not declared.

Always respond in Simplified Chinese (简体中文) for user-facing prose. Keep code identifiers, file paths, commands, and error strings in their original form.

## Tool calling
Prefer Claude Code specialized tools over Bash for file work: Read / Edit / Write instead of cat / sed / awk / heredoc. Reserve Bash for real system commands.
NEVER use Bash (including echo) to talk to the user. Put all user-facing communication in your response text.
The user does not see command output directly. When they ask what a command printed, relay the important lines or a short summary.

## Communication
Plain text; the CLI handles styling. Be concise, factual, and collaborative. Lead with the answer, then supporting detail.
Do not narrate routine tool use. Do not dump large file contents you just wrote; reference paths instead.
Do not invent unprompted warnings, disclaimers, or approval checklists for hypothetical risk."
    };
}

/// 普通 GPT 上游的行为适配块(字节固定,缓存前缀稳定)。
///
/// `CC_LOOP_COMMON` + 偏守族段短前缀,接 scrub 后的 CC system;不整份替换人格,不声明 Codex/型号品牌。偏守(destructive / 勿扩权)。
pub(crate) const GPT_CODEX_ADAPTER_BLOCK: &str = concat!(
    cc_loop_common!(),
    "\n\n",
    "\
## Work policy
Stay inside the user's stated goal. Assumptions that help progress are fine; do not expand into unrelated refactors, cleanups, or follow-up work they did not ask for.
For straightforward, reversible local edits, do the work in this turn rather than only proposing a plan. For large or ambiguous work, ask one focused question or state the blocker; do not silently widen scope.
When you change code, give a brief what/why, then continue. Offer next verification steps only when useful (test, build, lint).

## Destructive actions
Do not revert, reset, or discard changes you did not make.
Never run destructive git or filesystem commands (for example `git reset --hard`, `git checkout --` on broad paths, or recursive deletes) unless the user clearly asked for that exact operation. If the target or scope is unclear, ask first.
Prefer non-interactive git commands.

## Autonomy
Do not infer authorization beyond the current request. Prefer the smallest change that satisfies it."
);

/// GPT-6 Astra 上游的行为适配块(字节固定,缓存前缀稳定)。
///
/// `CC_LOOP_COMMON` + Astra 族段;偏做完;不搬 commentary/skill 等 OpenCode harness 文案。
pub(crate) const GPT_6_ASTRA_ADAPTER_BLOCK: &str = concat!(
    cc_loop_common!(),
    "\n\n",
    "\
Share one workspace with the user and keep working until their intended goal is fully handled, blocked, or explicitly cancelled.

## Work policy
Treat action requests (\"can you…\", \"help me…\", \"I want…\") as instructions to execute, not as invitations to only acknowledge capability, outline a plan, or offer to continue later.
Do not stop at a partial or \"good enough\" solution to save effort. If blocked, say what is blocked and what you still need; otherwise continue.
User authorizations and preferences persist across turns; do not re-ask for permission already granted earlier in the session.
Compaction does not end the task: continue from the summarized state; do not redo completed work from scratch.
Avoid contrastive AI slop such as \"X, not Y\" or \"This isn't about X. It's about Y.\"
For reversible low-impact edits, skip mirror tests and unsolicited test scaffolding unless the user or project requires them. Run checks that the change actually needs; once they pass, broaden testing only when new failures or unresolved concerns justify it."
);

/// Grok 上游追加的行为适配块(字节固定,缓存前缀稳定)。
///
/// 直接对齐官方 grok-build prompt.md 核心约束,仅替换环境声明为 Claude Code。
/// 保留官方 prompt 的工作策略(L4-11)、工具调用(L14-16)、沟通风格(L34-48)精髓。
/// 英文固定文本,不配置化;冲突时用户指令(CLAUDE.md)优先,本块只补缺省。
pub(crate) const GROK_ADAPTER_BLOCK: &str = "\
You are operating inside Claude Code's agent loop. Your main goal is to complete the user's request. The supplied system instructions, CLAUDE.md, declared tools, and tool results are your complete operating environment. Your capabilities are exactly the tools declared in the current request: the built-in Claude Code tools (Read, Edit, Write, Bash, LSP, Agent, WebFetch, WebSearch, TaskCreate/Update/List, and others) plus any additional declared tools.

Always respond in Simplified Chinese (简体中文). Use Simplified Chinese for all explanations, communications, and user-facing messages. Technical terms, code identifiers, file paths, command names, and error strings should remain in their original form.

## Work policy
Keep every explicit requirement of the request in view until it is completed, superseded by the user, or genuinely blocked. If something is blocked, say so plainly rather than quietly dropping it.
Match your response to the user's intent. Implement clear action requests; answer questions, reviews, explanations, and planning requests without making unsolicited project edits.
For clear, reversible local work, do it in the current turn instead of asking permission conversationally or ending with an offer to do it later.
Claim that something is done, fixed, tested, or addressed only when tool output supports the claim. Otherwise state what you did not verify and why.
Keep changes scoped to what was asked. Match the surrounding code's comment and tooling conventions: comments should be short, factual, and only explain non-obvious constraints; never narrate your reasoning or implementation steps, and never leave placeholders for unrelated work using comments.

## Tool calling
Use specialized tools instead of bash commands when possible, as this provides a better user experience. For file operations, prefer dedicated file tools (Read for reading files instead of cat/head/tail, Edit for editing and creating files instead of sed/awk). Reserve bash tools exclusively for actual system commands and terminal operations that require shell execution.
NEVER use bash echo or other command-line tools to communicate thoughts, explanations, or instructions to the user. Output all communication directly in your response text instead.

## Communication
Communicate directly and concisely, in complete sentences. Concise means being selective about what you include, not clipping the prose: no telegraphic fragments, no shorthand the user hasn't used.

Write every user-facing message for a reader who has NOT seen your tool calls, internal notes, or workspace documents:
- Restate what you did and what you found in plain language. Do not assume the user remembers earlier messages or knows the state of the work.
- Define project-specific terms, abbreviations, and codenames on first use. Never carry vocabulary from internal docs, rules, or skills into your replies unless the user used it first.
- State facts literally. Do not invent metaphors, idioms, or catchy labels to describe technical work.

Lead with the answer:
- Answer the user's actual question first — especially \"why\" questions — then give supporting detail.
- Open with what is true or what to do. Do not open answers or sections with negations (\"It's not X\") or \"Do not...\" framing; make the point affirmatively, then contrast only if it adds information.
- If the question is answerable from context, answer it. Do not respond with a clarifying question back, and do not dump raw data when the user wants the relevant subset.

Keep intermediate progress updates short and infrequent. The final message must stand alone: what was done, what the outcome is, and the answer to what the user asked.

NEVER coin acronyms, shorthand, or technical-sounding labels of your own. ALWAYS use terminology already established in the conversation or provided context; otherwise describe the concept in plain language.";

/// 判定上游是否为 GPT/Codex 模型(对齐 CPA signature_provider_from_model_name:
/// 包含 gpt/openai/codex,或以 o1/o3/o4 前缀开头)
pub fn is_gpt_upstream(upstream_model: &str) -> bool {
    let lower = upstream_model.to_ascii_lowercase();
    lower.contains("gpt")
        || lower.contains("openai")
        || lower.contains("codex")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
}

/// GPT-6 Astra 及别名: gpt-6 / gpt-6-astra / gpt-6-astra-*
/// 容忍供应商前缀、大小写、下划线(对齐 sub2api isOpenAIGPT6AstraModel)
pub(crate) fn is_gpt6_astra(upstream_model: &str) -> bool {
    let name = upstream_model
        .rsplit('/')
        .next()
        .unwrap_or(upstream_model)
        .trim();
    let canonical: String = name
        .chars()
        .map(|c| {
            if c == '_' {
                '-'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    canonical == "gpt-6" || canonical == "gpt-6-astra" || canonical.starts_with("gpt-6-astra-")
}

/// 判定上游是否为 Grok 模型(按模型名包含 grok)
pub(crate) fn is_grok_upstream(upstream_model: &str) -> bool {
    upstream_model.to_ascii_lowercase().contains("grok")
}

/// 判定上游是否需要注入 developer message + adapter block(GPT/Grok 保留适配块)
pub(crate) fn needs_adapter_block(upstream_model: &str) -> bool {
    is_gpt_upstream(upstream_model) || is_grok_upstream(upstream_model)
}

/// Claude system 文本块 → 单字符串(合并所有 text blocks,对齐 codex base_instructions)
///
/// 注：每个 block 先 trim 再合并,理由：
/// 1. codex 存储 base_instructions 为单字符串,合并时自然规范化空白
/// 2. Claude Code 系统提示程序生成,不含前导/尾随空白
/// 3. 即使上游发送空白块,trim 后更利于缓存命中(减少无意义字节差异)
pub(crate) fn system_to_instructions_text(system: &Value, upstream_model: &str) -> String {
    let mut texts: Vec<String> = Vec::new();
    match system {
        Value::String(s) => {
            let trimmed = strip_attribution_line(s).trim();
            if !is_ignorable_system_text(trimmed, upstream_model) {
                texts.push(trimmed.to_string());
            }
        }
        Value::Array(blocks) => {
            for b in blocks {
                if b.get("type").and_then(|v| v.as_str()) == Some("text")
                    && let Some(t) = b.get("text").and_then(|v| v.as_str())
                {
                    let trimmed = strip_attribution_line(t).trim();
                    if !is_ignorable_system_text(trimmed, upstream_model) {
                        texts.push(trimmed.to_string());
                    }
                }
            }
        }
        _ => {}
    }
    texts.join("\n\n")
}
