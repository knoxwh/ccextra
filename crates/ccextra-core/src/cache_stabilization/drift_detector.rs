//! PR-E6：缓存破坏漂移检测器。
//!
//! 对已知 LLM 端点上的每个入站请求，对 **cache 热区** 计算一个
//! [`StructuralHash`]：
//!
//! - `system` — 规范化 system prompt 字节的 SHA-256（Anthropic 的
//!   `body.system`；OpenAI Chat 的第一条 `role=system` 消息；
//!   OpenAI Responses 的 `body.instructions` 或第一条 input/messages 的 system/developer 条目）。
//! - `tools` — 稳定 tool 指纹字节的 SHA-256，不含描述。
//! - `early_messages` — 前 8 个消息形态条目（若不足 8 个则为全部）的
//!   规范化字节的 SHA-256，排除 OpenAI 的 system/developer 前缀条目。
//!   跳过预期可能变化且无害的活跃区尾部。窗口大小与 Anthropic
//!   cache_control slot 3 的覆盖范围一致（在典型本地多轮会话中，
//!   即最终 assistant/tool_result 尾部之前的历史）。
//!
//! 在有界 LRU 中按会话跟踪上一次的哈希。当同一会话的后续请求在任一维度上
//! 不一致时，发出一条 `cache_drift_observed` 日志行，列出发生漂移的维度。
//! **绝不修改请求体**——检测器是纯观察者。
//!
//! # 日志级别
//!
//! - **父级 `system`/`tools` 漂移 → WARN。** 跨轮对 system prompt 或
//!   tool 集合的真实变更值得呈现：它可能破坏 cache prefix，且可操作。
//! - **会话首次基线 `cache_drift_first_request` → DEBUG。** 只是为新会话
//!   播种结构指纹，不表示异常；默认 INFO 下静默，避免误当成告警。
//! - **会话级 `early_messages` 漂移 → DEBUG。** early 窗口包含当轮新的
//!   user 消息，它 *预期* 每轮都会变化——那是正常的会话更替，不是缓存破坏。
//!   上游响应中的 cache_read token 数才是判断前缀是否真正破坏的真相来源；
//!   检测器的 early_messages DEBUG 只是诊断噪音，默认 INFO 下不刷。
//!
//! # 会话身份
//!
//! 身份是两级：
//!
//! - **父级 bucket** — 与 [`crate::session::extract_claude_code_session`] 对齐：
//!   `x-claude-code-session-id`，否则 `metadata.user_id` 中的 session 尾缀，
//!   否则 `x-tklite-session-key`。`x-request-id` / `anonymous` 视为**不稳定**
//!   身份：跳过基线播种与比较（避免假阴性/假阳性），仅限速 DEBUG。
//! - **会话键** — 父级 bucket 加上 `:conv:` 以及
//!   `(model, 规范化首条会话消息)` 的截断 SHA-256。
//!   将共享同一父级 bucket 的并发会话分隔开；规范化形态会屏蔽
//!   `<system-reminder>` 块、丢弃不透明负载之外的 `cache_control` 标记，
//!   并排序对象键，使身份在每请求的更替中存活。
//!
//! # 隐私
//!
//! 原始 API 密钥和授权请求头从不被接受。不稳定父级（request-id /
//! anonymous）不写入 LRU。判别器只以哈希形式存储和记录——
//! 模型名和消息内容永远不会进入日志。
//!
//! # 成本
//!
//! - 对 (system, tools, early_messages) 各做一次 SHA-256 更新。
//!   在 8 KB 的 system prompt 上总计约 200us。
//! - 一次 LRU 查找 + 插入（`lru` crate，摊还 O(1)）。
//! - 一次 `tracing::debug!` 或 `tracing::warn!`。

use std::io::Write;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use http::HeaderMap;
use lru::LruCache;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::cache_stabilization::tool_def_normalize::sort_schema_keys_recursive;

/// 我们正在哈希的供应商请求体形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiKind {
    /// `POST /v1/messages`（Anthropic）。
    Anthropic,
    /// `POST /v1/chat/completions`（OpenAI）。
    OpenAiChat,
    /// `POST /v1/responses`（OpenAI Responses API）。
    OpenAiResponses,
}

impl std::fmt::Display for ApiKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiKind::Anthropic => write!(f, "anthropic"),
            ApiKind::OpenAiChat => write!(f, "openai-chat"),
            ApiKind::OpenAiResponses => write!(f, "openai-responses"),
        }
    }
}

/// cache 热区结构指纹（system / tools / early_messages；可选 soft-dim）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuralHash {
    pub system: [u8; 32],
    pub tools: [u8; 32],
    pub early_messages: [u8; 32],
    pub early_message_item_hashes: Vec<String>,
    /// 软维：tools description 指纹。仅 `DriftObserveOptions::tools_description`
    /// 开启时为 `Some`；不参与父级 WARN，仅会话级 DEBUG。
    pub tools_description: Option<[u8; 32]>,
}

/// 多少个消息形态条目算作"early"前缀。
const EARLY_MESSAGES_WINDOW: usize = 8;

/// 计算 `kind` 所隐含请求体形态的 [`StructuralHash`]。
///
/// **此函数从不修改输入。**
pub fn compute_structural_hash(body: &Value, kind: ApiKind) -> StructuralHash {
    compute_structural_hash_with(body, kind, DriftObserveOptions::default())
}

/// 计算结构哈希；`options.tools_description` 开启时额外填充软维。
pub fn compute_structural_hash_with(
    body: &Value,
    kind: ApiKind,
    options: DriftObserveOptions,
) -> StructuralHash {
    // system / early：只排对象键（等价 sort_schema_keys_recursive），不做
    // reminder/cache_control 全量 canonicalize——消除键序假阳，流式直写 SHA-256 无克隆。
    let system = hash_value_sorted(extract_system(body, kind).unwrap_or(&Value::Null));
    let tools_value = extract_tools(body);
    let tools = stable_tool_fingerprint_hash(tools_value);
    let tools_description = if options.tools_description {
        Some(tools_description_hash(tools_value))
    } else {
        None
    };
    let early_refs = extract_early_messages(body, kind);
    let early_messages = match early_refs.as_deref() {
        Some(items) => hash_value_slice_sorted(items),
        None => hash_value(&Value::Null),
    };
    let early_message_item_hashes = early_message_item_hashes(early_refs.as_deref());
    StructuralHash {
        system,
        tools,
        early_messages,
        early_message_item_hashes,
        tools_description,
    }
}

/// 提取 "system" 轴（借用，无克隆）。不存在时返回 `None`（调用方按 `Value::Null` 哈希）。
fn extract_system(body: &Value, kind: ApiKind) -> Option<&Value> {
    match kind {
        ApiKind::Anthropic => body.get("system"),
        ApiKind::OpenAiChat => body
            .get("messages")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter().find(|m| {
                    m.get("role")
                        .and_then(|r| r.as_str())
                        .is_some_and(is_openai_system_role)
                })
            })
            .and_then(|m| m.get("content")),
        ApiKind::OpenAiResponses => extract_responses_system(body),
    }
}

fn extract_responses_system(body: &Value) -> Option<&Value> {
    if let Some(instructions) = usable_responses_instructions(body) {
        return Some(instructions);
    }

    first_responses_system_content(body, "input")
        .or_else(|| first_responses_system_content(body, "messages"))
}

fn usable_responses_instructions(body: &Value) -> Option<&Value> {
    let instructions = body.get("instructions")?;
    match instructions {
        Value::Null => None,
        Value::String(s) if s.trim().is_empty() => None,
        _ => Some(instructions),
    }
}

fn first_responses_system_content<'a>(body: &'a Value, key: &str) -> Option<&'a Value> {
    body.get(key)
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter().find(|item| {
                item.get("role")
                    .and_then(Value::as_str)
                    .is_some_and(is_openai_system_role)
            })
        })
        .and_then(|item| item.get("content"))
}

/// 消息角色是否为 system prompt 角色（system 或 developer）。
/// Chat Completions 与 Responses 的提取都用它，使两种形态在什么算作
/// system 前缀上保持一致。
fn is_openai_system_role(role: &str) -> bool {
    matches!(role, "system" | "developer")
}

fn messages_array(body: &Value, kind: ApiKind) -> Option<&Vec<Value>> {
    match kind {
        ApiKind::Anthropic | ApiKind::OpenAiChat => body.get("messages").and_then(Value::as_array),
        ApiKind::OpenAiResponses => body
            .get("input")
            .and_then(Value::as_array)
            .or_else(|| body.get("messages").and_then(Value::as_array)),
    }
}

/// 请求是否为应从漂移检测中排除的附属后台请求。
///
/// Claude Code 会在与主会话相同的 session key 上发出后台请求——标题生成、
/// haiku 摘要等。这些请求的请求体形态（无 tools、单条消息）不同于主会话
/// （有 tools、多条消息）。若不过滤，漂移检测器会把这两种形态当作连续轮次
/// 比较，并在每个后台请求上发出虚假的 `cache_drift_observed` 警告。
///
/// 附属请求没有值得稳定的 cache prefix（单轮、无可复用前缀），
/// 因此为它们跳过漂移检测不会损失任何东西。
///
/// 启发式：`tools` 缺失/null/为空 且 非 system 消息数为 ≤ 1。消息数排除
/// OpenAI 的 `system`/`developer` 前缀条目，与 `extract_early_messages`
/// 保持一致，使附属判断与它所守护的哈希在什么算作"消息"上一致。
pub fn is_ancillary_request(body: &Value, kind: ApiKind) -> bool {
    // 当 tools 缺失、为 null 或为空数组时，它被视为"空"——三种情况都表示
    // "没有可用的 tools"，因此统一处理。
    let tools_empty = body
        .get("tools")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    let msg_count = non_system_message_count(body, kind);
    tools_empty && msg_count <= 1
}

/// 统计消息形态条目数，排除 OpenAI 的 `system`/`developer` 前缀条目，
/// 与 [`extract_early_messages`] 在哈希前应用的过滤一致。Anthropic 的
/// `messages` 内没有 system 角色（其 system prompt 是顶层字段），
/// 因此所有消息都计数。
fn non_system_message_count(body: &Value, kind: ApiKind) -> usize {
    let Some(messages) = messages_array(body, kind) else {
        return 0;
    };
    match kind {
        ApiKind::Anthropic => messages.len(),
        ApiKind::OpenAiChat | ApiKind::OpenAiResponses => messages
            .iter()
            .filter(|m| {
                m.get("role")
                    .and_then(Value::as_str)
                    .is_none_or(|s| !is_openai_system_role(s))
            })
            .count(),
    }
}

/// 提取 "tools" 轴（借用，无克隆）。
fn extract_tools(body: &Value) -> &Value {
    body.get("tools").unwrap_or(&Value::Null)
}

/// 提取前 [`EARLY_MESSAGES_WINDOW`] 个消息形态条目（借用，无克隆）。
/// 消息数组缺失时返回 `None`（调用方按 `Value::Null` 哈希）。
fn extract_early_messages(body: &Value, kind: ApiKind) -> Option<Vec<&Value>> {
    let messages = messages_array(body, kind)?;
    let early: Vec<&Value> = match kind {
        ApiKind::OpenAiChat | ApiKind::OpenAiResponses => messages
            .iter()
            .filter(|m| {
                m.get("role")
                    .and_then(Value::as_str)
                    .is_none_or(|s| !is_openai_system_role(s))
            })
            .take(EARLY_MESSAGES_WINDOW)
            .collect(),
        ApiKind::Anthropic => messages.iter().take(EARLY_MESSAGES_WINDOW).collect(),
    };
    Some(early)
}

/// 属于用户会话的第一条消息形态条目，排除 system/developer 前缀条目。
/// 用作会话隔离的会话判别器。
///
/// - Anthropic：`messages[0]`（`messages` 内无 system 角色）。
/// - OpenAI Chat：第一条 role 不是 system/developer 的 `messages[]` 条目。
/// - OpenAI Responses：第一条携带 role 字段且不是 system/developer 的
///   `input[]`（回退 `messages[]`）条目。无 role 的条目
///   （function_call_output、reasoning）会被跳过——它们只在首次交换后才出现，
///   无法锚定一个会话。
fn first_conversation_message(body: &Value, kind: ApiKind) -> Option<Value> {
    let messages = messages_array(body, kind)?;
    match kind {
        ApiKind::Anthropic => messages.first().cloned(),
        ApiKind::OpenAiChat | ApiKind::OpenAiResponses => messages
            .iter()
            .find(|m| {
                m.get("role")
                    .and_then(Value::as_str)
                    .is_some_and(|r| !is_openai_system_role(r))
            })
            .cloned(),
    }
}

/// 替换判别器输入中每个 `<system-reminder>...</system-reminder>` 跨度的占位符。
/// Claude Code 会把这些块注入第一条 user 消息，其中包含每请求动态内容
/// （CWD、gitStatus、日期）；屏蔽可让会话身份在多次轮次间保持稳定。
const REMINDER_PLACEHOLDER: &str = "<system-reminder>[masked]</system-reminder>";

/// 将 `s` 中的每个 `<system-reminder>...</system-reminder>` 跨度替换为
/// [`REMINDER_PLACEHOLDER`]。顺序跨度扫描器；处理多个块。未闭合的起始标签
/// 保持原样——无论哪种方式都确定。
fn mask_reminders_in_string(s: &str) -> String {
    const OPEN: &str = "<system-reminder";
    const CLOSE: &str = "</system-reminder>";
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    loop {
        let Some(open_idx) = rest.find(OPEN) else {
            out.push_str(rest);
            break;
        };
        let after_open = &rest[open_idx..];
        // 起始标签可能携带属性；先找到它的 `>`。
        let Some(tag_end) = after_open.find('>') else {
            out.push_str(rest);
            break;
        };
        let body_start = open_idx + tag_end + 1;
        let Some(close_idx) = rest[body_start..].find(CLOSE) else {
            out.push_str(rest);
            break;
        };
        let span_end = body_start + close_idx + CLOSE.len();
        out.push_str(&rest[..open_idx]);
        out.push_str(REMINDER_PLACEHOLDER);
        rest = &rest[span_end..];
    }
    out
}

/// 就地屏蔽消息形态字符串内容（字符串内容和块数组 `text` 字段）中的
/// reminder 块。
fn mask_reminders_in_value(value: &mut Value) {
    match value {
        Value::String(s) => {
            if s.contains("<system-reminder") {
                *s = mask_reminders_in_string(s);
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                mask_reminders_in_value(item);
            }
        }
        Value::Object(map) => {
            for (_k, v) in map.iter_mut() {
                mask_reminders_in_value(v);
            }
        }
        _ => {}
    }
}

/// 子树为不透明用户负载的键：其中 `cache_control` 是数据而非缓存断点标记，
/// 必须保留。
fn is_opaque_payload_key(key: &str) -> bool {
    matches!(key, "input" | "arguments" | "json")
}

/// 就地移除不透明负载子树之外的 `cache_control` 键。
fn remove_cache_control(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items.iter_mut() {
                remove_cache_control(item);
            }
        }
        Value::Object(map) => {
            map.remove("cache_control");
            for (k, v) in map.iter_mut() {
                if is_opaque_payload_key(k) {
                    continue;
                }
                remove_cache_control(v);
            }
        }
        _ => {}
    }
}

/// 规范化判别器字节：克隆消息、屏蔽 reminders、丢弃不透明负载之外的
/// `cache_control` 标记，然后递归排序所有对象键。数组顺序和标量值保持不变。
fn canonicalize_discriminator(value: &Value) -> Value {
    let mut v = value.clone();
    mask_reminders_in_value(&mut v);
    remove_cache_control(&mut v);
    sort_schema_keys_recursive(&mut v);
    v
}

/// `sha2` 0.11 不实现 `std::io::Write`；薄包装把序列化字节直接喂给 `Sha256`，
/// 避免构造中间 `Vec<u8>`。
struct Sha256Writer(Sha256);

impl Sha256Writer {
    fn new() -> Self {
        Self(Sha256::new())
    }

    fn finalize(self) -> [u8; 32] {
        let digest = self.0.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }
}

impl Write for Sha256Writer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 将 `&Value` 流式序列化写入 `Sha256Writer`。
///
/// - `sort_keys == false`：按当前键序输出，与 `serde_json::to_vec` 逐字节一致。
/// - `sort_keys == true`：对象键按 `str` 字节序递归排序输出，与先 `sort_all_objects`
///   再 `serde_json::to_vec` 逐字节一致。
///
/// 字符串转义与数字字面量（含 `arbitrary_precision`）全部交由 `serde_json::to_writer`
/// 输出，绝不手写转义或数字格式化。
fn write_json_value(w: &mut Sha256Writer, value: &Value, sort_keys: bool) -> std::io::Result<()> {
    if !sort_keys {
        return serde_json::to_writer(w, value).map_err(std::io::Error::other);
    }
    match value {
        Value::Null => w.write_all(b"null"),
        Value::Bool(true) => w.write_all(b"true"),
        Value::Bool(false) => w.write_all(b"false"),
        Value::Number(n) => serde_json::to_writer(&mut *w, n).map_err(std::io::Error::other),
        Value::String(s) => serde_json::to_writer(&mut *w, s).map_err(std::io::Error::other),
        Value::Array(arr) => {
            w.write_all(b"[")?;
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    w.write_all(b",")?;
                }
                write_json_value(w, item, true)?;
            }
            w.write_all(b"]")
        }
        Value::Object(map) => {
            w.write_all(b"{")?;
            let mut entries: Vec<(&str, &Value)> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
            for (i, (k, v)) in entries.into_iter().enumerate() {
                if i > 0 {
                    w.write_all(b",")?;
                }
                serde_json::to_writer(&mut *w, k).map_err(std::io::Error::other)?;
                w.write_all(b":")?;
                write_json_value(w, v, true)?;
            }
            w.write_all(b"}")
        }
    }
}

/// `serde_json::to_vec(value)` 的流式 SHA-256（无克隆、无中间 `Vec<u8>`）。
fn hash_value(value: &Value) -> [u8; 32] {
    let mut w = Sha256Writer::new();
    let _ = write_json_value(&mut w, value, false);
    w.finalize()
}

/// 对 `&Value` 递归排对象键后流式哈希，不克隆也不修改输入；数组元素顺序保留。
fn hash_value_sorted(value: &Value) -> [u8; 32] {
    let mut w = Sha256Writer::new();
    let _ = write_json_value(&mut w, value, true);
    w.finalize()
}

/// 将 `&[&Value]` 按 JSON 数组形式递归排对象键后流式哈希（无克隆）。
fn hash_value_slice_sorted(items: &[&Value]) -> [u8; 32] {
    let mut w = Sha256Writer::new();
    let _ = w.write_all(b"[");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            let _ = w.write_all(b",");
        }
        let _ = write_json_value(&mut w, item, true);
    }
    let _ = w.write_all(b"]");
    w.finalize()
}

/// early-messages 窗口中每条消息的逐条 12 位十六进制 SHA-256 前缀。
///
/// 每个摘要只保留前 12 个十六进制字符（6 字节），以最小化 LRU 内存，
/// 同时仍为位置级漂移识别提供足够的碰撞抵抗力。
fn early_message_item_hashes(messages: Option<&[&Value]>) -> Vec<String> {
    messages.map_or_default(|items| {
        items
            .iter()
            .map(|v| hex_prefix(&hash_value_sorted(v), 6))
            .collect()
    })
}

/// tools 数组的稳定指纹哈希。
///
/// 只包含身份 + 结构字段（tool type、name、input schema），排除易变的
/// `description`——它可能携带每请求动态文本（permissions、CWD、file-state），
/// 会导致结构哈希不必要地漂移。
///
/// 支持三种 tool 形态：
/// - **OpenAI function**：`tools[i].type` + `tools[i].function.{name, parameters}`
/// - **Anthropic**：`tools[i].type` + `tools[i].{name, input_schema}`
/// - **Responses direct**：`tools[i].type` + `tools[i].{name, parameters}`
///
/// 指纹按 (name, type, schema_hash) 排序，因此 tool 顺序变化不会导致哈希漂移。
/// schema 键被递归排序以实现确定性哈希——即使 normalize 阶段尚未运行也自足。
fn stable_tool_fingerprint_hash(tools: &Value) -> [u8; 32] {
    let Some(tools_arr) = tools.as_array() else {
        return hash_value(&Value::Null);
    };

    struct ToolFingerprint<'a> {
        is_function: bool,
        tool_type: &'a Value,
        name: &'a Value,
        schema: &'a Value,
        schema_hash: [u8; 32],
    }

    let mut fingerprints: Vec<ToolFingerprint<'_>> = tools_arr
        .iter()
        .map(|tool| {
            // OpenAI function 形态：tools[i].function.{name, parameters}
            if let Some(func) = tool.get("function") {
                let schema = func.get("parameters").unwrap_or(&Value::Null);
                ToolFingerprint {
                    is_function: true,
                    tool_type: tool.get("type").unwrap_or(&Value::Null),
                    name: func.get("name").unwrap_or(&Value::Null),
                    schema,
                    schema_hash: hash_value_sorted(schema),
                }
            } else {
                // 非 function 形态（Anthropic / Responses direct）。
                // 始终包含顶层 type，以避免同名的不同 tool 类型之间发生碰撞。
                // 优先用 parameters（Responses direct），回退到 input_schema（Anthropic）。
                let schema = tool
                    .get("parameters")
                    .or_else(|| tool.get("input_schema"))
                    .unwrap_or(&Value::Null);
                ToolFingerprint {
                    is_function: false,
                    tool_type: tool.get("type").unwrap_or(&Value::Null),
                    name: tool.get("name").unwrap_or(&Value::Null),
                    schema,
                    schema_hash: hash_value_sorted(schema),
                }
            }
        })
        .collect();

    // 按 (name, type, schema_hash) 排序指纹以获得确定性顺序。当重复的
    // name + type 具有不同 schema 时避免碰撞——tool 顺序变化不再导致哈希漂移。
    fingerprints.sort_by(|a, b| {
        let name_a = a.name.as_str().unwrap_or("");
        let name_b = b.name.as_str().unwrap_or("");
        let type_a = a.tool_type.as_str().unwrap_or("");
        let type_b = b.tool_type.as_str().unwrap_or("");

        name_a
            .cmp(name_b)
            .then_with(|| type_a.cmp(type_b))
            .then_with(|| a.schema_hash.cmp(&b.schema_hash))
    });

    // 外层指纹对象键序固定为 type, name, parameters|schema（不对外层键排序），
    // 仅对嵌套 schema 递归排键序——与原 Map 构造 + sort_schema_keys_recursive(schema) 逐字节一致。
    let mut w = Sha256Writer::new();
    let _ = w.write_all(b"[");
    for (i, fp) in fingerprints.iter().enumerate() {
        if i > 0 {
            let _ = w.write_all(b",");
        }
        let _ = w.write_all(b"{\"type\":");
        let _ = write_json_value(&mut w, fp.tool_type, false);
        let _ = w.write_all(b",\"name\":");
        let _ = write_json_value(&mut w, fp.name, false);
        if fp.is_function {
            let _ = w.write_all(b",\"parameters\":");
        } else {
            let _ = w.write_all(b",\"schema\":");
        }
        let _ = write_json_value(&mut w, fp.schema, true);
        let _ = w.write_all(b"}");
    }
    let _ = w.write_all(b"]");
    w.finalize()
}

/// tools[] description 软维指纹（按 name 排序后哈希 description 文本）。
/// 默认关闭；开启后仅用于会话级 DEBUG，永不进入父级 WARN。
fn tools_description_hash(tools: &Value) -> [u8; 32] {
    let Some(tools_arr) = tools.as_array() else {
        return hash_value(&Value::Null);
    };
    let mut pairs: Vec<(&str, &str)> = tools_arr
        .iter()
        .map(|tool| {
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .or_else(|| {
                    tool.get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("");
            let desc = tool
                .get("description")
                .and_then(Value::as_str)
                .or_else(|| {
                    tool.get("function")
                        .and_then(|f| f.get("description"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("");
            (name, desc)
        })
        .collect();
    pairs.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(b.1)));
    let mut hasher = Sha256::new();
    for (name, desc) in pairs {
        hasher.update(name.as_bytes());
        hasher.update([0u8]);
        hasher.update(desc.as_bytes());
        hasher.update([0u8]);
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// 在父级 bucket 级别跟踪的 system/tools-only 基线。
///
/// 与逐会话的 [`StructuralHash`] 分开维护，使身份轮换（历史压缩重写首条
/// 消息，或真正的新会话）无法悄悄吞掉对 system prompt 或 tool 集合的真实变更。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParentBaseline {
    system: [u8; 32],
    tools: [u8; 32],
}

/// 父级 system/tools 漂移后等待与上游 cache usage 关联的 pending。
#[derive(Debug, Clone)]
struct PendingUsageCorr {
    session_key_hash: String,
    drift_dims: String,
    identity_rotated: bool,
}

/// 由一个互斥锁守护：会话哈希、父级基线、usage 关联 pending。
type DriftCaches = (
    LruCache<String, StructuralHash>,
    LruCache<String, ParentBaseline>,
    LruCache<String, PendingUsageCorr>,
);

/// 不稳定父级 DEBUG 的最小间隔（毫秒）。
const UNSTABLE_PARENT_LOG_INTERVAL_MS: u64 = 5_000;

/// 有界 会话 → 上次所见哈希 状态。
///
/// 两个 map 共享一个互斥锁，使每个请求的两次比较都保持原子性：
///
/// - `cache`：会话身份 → 完整 [`StructuralHash`]。
/// - `parent_cache`：父级 bucket → `ParentBaseline`。
#[derive(Clone)]
pub struct DriftState {
    cache: Arc<Mutex<DriftCaches>>,
    /// 上次发出 `cache_drift_unstable_parent` 的墙钟毫秒（限速）。
    last_unstable_log_ms: Arc<AtomicU64>,
    /// 跳过的不稳定父级次数（可选计数，无锁）。
    pub unstable_parent_skips: Arc<AtomicU64>,
}

impl DriftState {
    /// 构建一个新的 `DriftState`，每个 map 有界为 `capacity` 个条目。
    ///
    /// # Panics
    ///
    /// 当 `capacity == 0` 时 panic。
    pub fn new(capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity).expect("DriftState capacity must be > 0");
        Self {
            cache: Arc::new(Mutex::new((
                LruCache::new(cap),
                LruCache::new(cap),
                LruCache::new(cap),
            ))),
            last_unstable_log_ms: Arc::new(AtomicU64::new(0)),
            unstable_parent_skips: Arc::new(AtomicU64::new(0)),
        }
    }

    /// 不稳定父级：计数 + 限速 DEBUG，不写 LRU。
    fn note_unstable_parent(&self, parent: &str) {
        self.unstable_parent_skips.fetch_add(1, Ordering::Relaxed);
        let now_ms = unix_ms_now();
        let prev = self.last_unstable_log_ms.load(Ordering::Relaxed);
        if now_ms.saturating_sub(prev) < UNSTABLE_PARENT_LOG_INTERVAL_MS {
            return;
        }
        if self
            .last_unstable_log_ms
            .compare_exchange(prev, now_ms, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let kind = if parent == "anonymous" {
            "anonymous"
        } else if parent.starts_with("request:") {
            "request_id"
        } else {
            "other"
        };
        tracing::debug!(
            event = "cache_drift_unstable_parent",
            parent_kind = kind,
            skips = self.unstable_parent_skips.load(Ordering::Relaxed),
            "cache_drift skipped ephemeral parent bucket; no baseline"
        );
    }
}

fn unix_ms_now() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl std::fmt::Debug for DriftState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let len = self.cache.lock().map_or(0, |c| c.0.len());
        f.debug_struct("DriftState").field("len", &len).finish()
    }
}

/// 将 `current` 与 `identity` 上次看到的哈希比较，并发出结构化 `tracing` 事件。
///
/// 会话级（完整三维，以 `identity.conversation` 为键）：
///
/// - 首次：DEBUG `cache_drift_first_request`（播种基线，非告警）
/// - 哈希相同：无事件
/// - 任一维度不同：DEBUG `cache_drift_observed`
///
/// 父级（仅 system/tools，以 `identity.parent` 为键）：
///
/// - 不匹配：当会话基线也是新的（压缩 / 新会话）时，发出带
///   `identity_rotated=true` 的 `cache_drift_observed`，
///   使真实的 system/tools 变更无法藏在身份轮换背后。
///
/// 返回是否写入了 usage 关联 pending（即父级 WARN 是否发生）。
pub fn observe_drift(
    state: &DriftState,
    identity: &SessionIdentity,
    current: StructuralHash,
) -> bool {
    let session_key = identity.conversation.as_str();
    let session_prefix = session_key_log_prefix(session_key);
    let mut caches = match state.cache.lock() {
        Ok(c) => c,
        Err(poisoned) => {
            tracing::warn!(
                event = "cache_drift_state_mutex_poisoned",
                "drift detector mutex poisoned; recovering"
            );
            poisoned.into_inner()
        }
    };
    let (cache, parent_cache, pending_cache) = &mut *caches;

    let parent_dims = update_parent_baseline(parent_cache, identity, &current);

    let conversation_is_new = !cache.contains(session_key);
    let wrote_pending = !parent_dims.is_empty();
    if wrote_pending {
        let dims_joined = parent_dims.join(",");
        tracing::warn!(
            event = "cache_drift_observed",
            scope = "parent",
            session_key_hash = %session_prefix,
            drift_dims = %dims_joined,
            identity_rotated = conversation_is_new,
            current_hash_prefix = %structural_hash_log_prefix(&current),
            "cache_drift detector observed parent-level system/tools change"
        );
        // O(1) pending：供响应路径 usage 关联；不延长锁持有逻辑之外的工作。
        pending_cache.put(
            identity.parent.clone(),
            PendingUsageCorr {
                session_key_hash: session_prefix.clone(),
                drift_dims: dims_joined,
                identity_rotated: conversation_is_new,
            },
        );
    }

    match cache.get(session_key).cloned() {
        None => {
            tracing::debug!(
                event = "cache_drift_first_request",
                session_key_hash = %session_prefix,
                current_hash_prefix = %structural_hash_log_prefix(&current),
                "cache_drift detector observed a new session"
            );
            cache.put(session_key.to_string(), current);
        }
        Some(previous) if previous == current => {
            cache.put(session_key.to_string(), current);
        }
        Some(previous) => {
            let dims = conversation_drift_dims(&previous, &current);
            if !dims.is_empty() {
                log_conversation_drift(&session_prefix, &previous, &current, &dims);
            }
            cache.put(session_key.to_string(), current);
        }
    }
    wrote_pending
}

/// drift 观测可选开关。默认全关：热路径成本与今日等价。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DriftObserveOptions {
    /// 是否额外计算 tools description 软维（仅会话级 DEBUG，永不进父级 WARN）。
    pub tools_description: bool,
}

/// 热路径入口：按开关观测结构漂移。**绝不修改** `body`。
///
/// - `enabled == false`：直接返回
/// - [`is_ancillary_request`]：跳过（避免标题生成等后台请求污染会话基线）
/// - 否则：优先用转换前 `cc_session` 派生父级并判稳定 → `conversation_discriminator` → `compute_structural_hash_with` → [`observe_drift`]
///
/// 仅在父级 WARN 写入 usage pending 时返回 `Some(parent)`，供响应路径
/// 按需接线 `tap_drift_cache_usage`；稳定会话的播种/无漂移请求返回 `None`
///（避免每请求打开 SSE 解析旁路）。
pub fn maybe_observe_request_drift_with(
    enabled: bool,
    state: &DriftState,
    headers: &HeaderMap,
    body: &Value,
    kind: ApiKind,
    cc_session: Option<&str>,
    options: DriftObserveOptions,
) -> Option<String> {
    if !enabled {
        return None;
    }
    if is_ancillary_request(body, kind) {
        return None;
    }
    let parent = derive_parent_bucket_with_session(headers, body, cc_session);
    // 不稳定父级：在计算会话判别器与结构哈希之前跳过，避免每请求 SHA-256 + LRU 写入。
    if !is_stable_parent_bucket(&parent) {
        state.note_unstable_parent(&parent);
        return None;
    }
    let discriminator = conversation_discriminator(body, kind);
    let identity = SessionIdentity {
        conversation: format!("{parent}:conv:{discriminator}"),
        parent: parent.clone(),
    };
    let hash = compute_structural_hash_with(body, kind, options);
    if observe_drift(state, &identity, hash) {
        Some(parent)
    } else {
        None
    }
}

/// 用上游 `cache_read` / `cache_creation` 对照先前父级结构漂移（O(1) pending 弹出）。
///
/// - 无 pending：立即返回（热路径无分配）。
/// - 有 pending：弹出并**必定**发出 DEBUG `cache_drift_usage_correlated`
///   （父级 WARN 已稀有，不再限速丢弃，避免 pop 后丢关联）。
/// - **不修改请求**；可在响应路径调用。
pub fn observe_cache_usage(
    state: &DriftState,
    parent_bucket: &str,
    cache_read: i64,
    cache_creation: i64,
) {
    if parent_bucket.is_empty() || !is_stable_parent_bucket(parent_bucket) {
        return;
    }
    let pending = {
        let mut caches = match state.cache.lock() {
            Ok(c) => c,
            Err(poisoned) => poisoned.into_inner(),
        };
        caches.2.pop(parent_bucket)
    };
    let Some(pending) = pending else {
        return;
    };

    let cache_miss_suspected = cache_read == 0 && cache_creation > 0;
    tracing::debug!(
        event = "cache_drift_usage_correlated",
        session_key_hash = %pending.session_key_hash,
        drift_dims = %pending.drift_dims,
        identity_rotated = pending.identity_rotated,
        cache_read_input_tokens = cache_read,
        cache_creation_input_tokens = cache_creation,
        cache_miss_suspected,
        "cache_drift correlated parent structural change with upstream cache usage"
    );
}

/// 记录会话级漂移（early_messages 变化）。
/// 在可用时发出带详细差异信息的 DEBUG 级日志。
fn log_conversation_drift(
    session_prefix: &str,
    previous: &StructuralHash,
    current: &StructuralHash,
    dims: &[&'static str],
) {
    let dims_has_early = dims.contains(&"early_messages");
    let dims = dims.join(",");
    let previous_hash_prefix = structural_hash_log_prefix(previous);
    let current_hash_prefix = structural_hash_log_prefix(current);

    match first_early_message_difference(previous, current) {
        Some(diff) if dims_has_early => match (diff.previous_hash, diff.current_hash) {
            (Some(previous_item_hash), Some(current_item_hash)) => tracing::debug!(
                event = "cache_drift_observed",
                scope = "conversation",
                session_key_hash = %session_prefix,
                drift_dims = %dims,
                previous_hash_prefix = %previous_hash_prefix,
                current_hash_prefix = %current_hash_prefix,
                early_message_first_diff_index = diff.index,
                early_message_previous_item_hash = %previous_item_hash,
                early_message_current_item_hash = %current_item_hash,
                "cache_drift detector observed structural change between turns"
            ),
            (Some(previous_item_hash), None) => tracing::debug!(
                event = "cache_drift_observed",
                scope = "conversation",
                session_key_hash = %session_prefix,
                drift_dims = %dims,
                previous_hash_prefix = %previous_hash_prefix,
                current_hash_prefix = %current_hash_prefix,
                early_message_first_diff_index = diff.index,
                early_message_previous_item_hash = %previous_item_hash,
                "cache_drift detector observed structural change between turns"
            ),
            (None, Some(current_item_hash)) => tracing::debug!(
                event = "cache_drift_observed",
                scope = "conversation",
                session_key_hash = %session_prefix,
                drift_dims = %dims,
                previous_hash_prefix = %previous_hash_prefix,
                current_hash_prefix = %current_hash_prefix,
                early_message_first_diff_index = diff.index,
                early_message_current_item_hash = %current_item_hash,
                "cache_drift detector observed structural change between turns"
            ),
            _ => tracing::debug!(
                event = "cache_drift_observed",
                scope = "conversation",
                session_key_hash = %session_prefix,
                drift_dims = %dims,
                previous_hash_prefix = %previous_hash_prefix,
                current_hash_prefix = %current_hash_prefix,
                early_message_first_diff_index = diff.index,
                "cache_drift detector observed structural change between turns"
            ),
        },
        _ => tracing::debug!(
            event = "cache_drift_observed",
            scope = "conversation",
            session_key_hash = %session_prefix,
            drift_dims = %dims,
            previous_hash_prefix = %previous_hash_prefix,
            current_hash_prefix = %current_hash_prefix,
            "cache_drift detector observed structural change between turns"
        ),
    }
}

/// 更新父级基线，若发生变化则返回漂移维度。
/// 返回发生漂移的维度名向量（"system"、"tools"）。
fn update_parent_baseline(
    parent_cache: &mut lru::LruCache<String, ParentBaseline>,
    identity: &SessionIdentity,
    current: &StructuralHash,
) -> Vec<&'static str> {
    let parent_baseline = ParentBaseline {
        system: current.system,
        tools: current.tools,
    };

    let mut parent_dims: Vec<&'static str> = Vec::with_capacity(2);

    if let Some(previous_parent) = parent_cache.get(&identity.parent).copied() {
        if previous_parent.system != parent_baseline.system {
            parent_dims.push("system");
        }
        if previous_parent.tools != parent_baseline.tools {
            parent_dims.push("tools");
        }
    }

    parent_cache.put(identity.parent.clone(), parent_baseline);
    parent_dims
}

/// 两级漂移身份。
///
/// - `parent` — 来自请求头的 bucket（未变的旧逻辑）。
///   跟踪 system/tools-only 基线，使压缩或身份轮换无法悄悄吞掉真实的
///   system/tools 变更。
/// - `conversation` — parent 加上规范化 `(model, first_conversation_message)`
///   的判别器哈希。将共享一个父级 bucket 的并发会话分隔开。
///
/// 两个字符串都是不透明的；绝不直接记录它们。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIdentity {
    pub parent: String,
    pub conversation: String,
}

/// 从请求头和已稳定化的请求体派生漂移身份。
///
/// 父级 bucket 优先级顺序：
///
/// 1. Claude Code 会话（[`crate::session::extract_claude_code_session`]：
///    头 `x-claude-code-session-id`，否则 `metadata.user_id` session 尾缀）。
/// 2. `x-tklite-session-key` — 外部注入的不透明 sidecar bucket。
/// 3. `x-request-id`（哈希）——**不稳定**，观测路径会跳过基线。
/// 4. `"anonymous"` — **不稳定**。
///
/// 判别器是 `SHA-256(规范化 model + 规范化首条会话消息)`，截断为 16 个
/// 十六进制字符并与父级 bucket 组合。缺失的 model 哈希为 `"nomodel"`，
/// 缺失的消息为 `Value::Null`——身份派生从不失败，也从不修改请求体。
pub fn derive_session_key(headers: &HeaderMap, body: &Value, kind: ApiKind) -> SessionIdentity {
    let parent = derive_parent_bucket(headers, body);
    let discriminator = conversation_discriminator(body, kind);
    SessionIdentity {
        conversation: format!("{parent}:conv:{discriminator}"),
        parent,
    }
}

/// 稳定父级：可跨轮比较。`request:` / `anonymous` 为瞬时身份，不播种基线。
pub fn is_stable_parent_bucket(parent: &str) -> bool {
    !(parent == "anonymous" || parent.starts_with("request:"))
}

/// 父级 bucket 派生：优先使用转换前提取的 `cc_session`（避免 OpenAI 转换丢弃
/// `metadata.user_id` 后父级退化）；为 `None` 时完整沿用 [`derive_parent_bucket`]。
fn derive_parent_bucket_with_session(
    headers: &HeaderMap,
    body: &Value,
    cc_session: Option<&str>,
) -> String {
    if let Some(session_id) = cc_session.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("claude-code:{session_id}");
    }
    derive_parent_bucket(headers, body)
}

/// 父级 bucket 派生（头 + body.metadata.user_id）。
fn derive_parent_bucket(headers: &HeaderMap, body: &Value) -> String {
    if let Some(session_id) = crate::session::extract_claude_code_session(headers, body) {
        return format!("claude-code:{session_id}");
    }

    if let Some(session_key) = headers
        .get("x-tklite-session-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        return format!("tklite:{session_key}");
    }

    if let Some(request_id) = headers.get("x-request-id").and_then(|v| v.to_str().ok()) {
        return format!("request:{}", hash_secret(request_id));
    }

    "anonymous".to_string()
}

/// `(model, first_conversation_message)` 的 16 位十六进制字符判别器。
fn conversation_discriminator(body: &Value, kind: ApiKind) -> String {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("nomodel");
    let first_message = first_conversation_message(body, kind).unwrap_or(Value::Null);
    let canonical = canonicalize_discriminator(&first_message);

    let mut hasher = Sha256::new();
    hasher.update(model.as_bytes());
    hasher.update([0u8]); // 分隔符：model 长度无界
    hasher.update(serde_json::to_vec(&canonical).unwrap_or_default());
    let digest = hasher.finalize();
    hex_prefix(&digest, 8)
}

/// SHA-256(session_key) 的 16 字符十六进制前缀。
fn session_key_log_prefix(session_key: &str) -> String {
    let digest = Sha256::digest(session_key.as_bytes());
    hex_prefix(&digest, 16)
}

/// 拼接后的结构哈希的 12 字符十六进制前缀。
fn structural_hash_log_prefix(hash: &StructuralHash) -> String {
    let mut hasher = Sha256::new();
    hasher.update(hash.system);
    hasher.update(hash.tools);
    hasher.update(hash.early_messages);
    let digest = hasher.finalize();
    hex_prefix(&digest, 12)
}

/// 前 `take` 字节的小写十六进制。
fn hex_prefix(bytes: &[u8], take: usize) -> String {
    let take = take.min(bytes.len());
    let mut out = String::with_capacity(take * 2);
    for b in &bytes[..take] {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

/// 两个轮次之间 early-message 条目哈希首次不同的位置。
struct EarlyMessageDifference {
    index: usize,
    previous_hash: Option<String>,
    current_hash: Option<String>,
}

/// 找到 `previous` 与 `current` 之间哈希不同的第一条 early-message 条目。
/// 所有条目都匹配时返回 `None`。
fn first_early_message_difference(
    previous: &StructuralHash,
    current: &StructuralHash,
) -> Option<EarlyMessageDifference> {
    let max_len = previous
        .early_message_item_hashes
        .len()
        .max(current.early_message_item_hashes.len());

    for index in 0..max_len {
        let previous_item = previous.early_message_item_hashes.get(index);
        let current_item = current.early_message_item_hashes.get(index);
        if previous_item != current_item {
            return Some(EarlyMessageDifference {
                index,
                previous_hash: previous_item.cloned(),
                current_hash: current_item.cloned(),
            });
        }
    }
    None
}

/// 判断 `early_messages` 变化是否仅为窗口自然前缀增长：
/// `curr` 条数严格大于 `prev`，且 `prev` 的所有条目哈希与 `curr` 对应前缀逐项相等。
/// 收缩（条数变少）或任一既有条目变化均返回 `false`。
fn is_early_messages_prefix_growth(prev: &StructuralHash, curr: &StructuralHash) -> bool {
    curr.early_message_item_hashes.len() > prev.early_message_item_hashes.len()
        && prev
            .early_message_item_hashes
            .iter()
            .zip(curr.early_message_item_hashes.iter())
            .all(|(p, c)| p == c)
}

/// 会话级实际漂移维度（豁免 `early_messages` 窗口自然前缀增长）。
fn conversation_drift_dims(prev: &StructuralHash, curr: &StructuralHash) -> Vec<&'static str> {
    let mut dims: Vec<&'static str> = Vec::with_capacity(4);
    if prev.system != curr.system {
        dims.push("system");
    }
    if prev.tools != curr.tools {
        dims.push("tools");
    }
    if prev.early_messages != curr.early_messages && !is_early_messages_prefix_growth(prev, curr) {
        dims.push("early_messages");
    }
    // 软维：仅两边都启用时比较；不进入父级 WARN。
    match (prev.tools_description, curr.tools_description) {
        (Some(a), Some(b)) if a != b => dims.push("tools_description"),
        _ => {}
    }
    dims
}

/// 逗号连接的漂移维度列表。
#[cfg(test)]
fn drift_dims(prev: &StructuralHash, curr: &StructuralHash) -> String {
    conversation_drift_dims(prev, curr).join(",")
}

/// `secret` 的 SHA-256，截断为 16 个十六进制字符。
fn hash_secret(secret: &str) -> String {
    let digest = Sha256::digest(secret.as_bytes());
    hex_prefix(&digest, 16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn anthropic_body(system: &str, tools: Value, msgs: Vec<&str>) -> Value {
        let messages: Vec<Value> = msgs
            .into_iter()
            .map(|t| json!({"role": "user", "content": t}))
            .collect();
        json!({
            "model": "claude-3-5-sonnet-20241022",
            "system": system,
            "tools": tools,
            "messages": messages,
        })
    }

    fn make_state() -> DriftState {
        DriftState::new(8)
    }

    /// 使用固定父级 bucket 和给定会话标签的身份。
    /// 测试 `observe_drift` 状态处理的用例使用它，因此不依赖请求头/请求体派生。
    fn identity(conv: &str) -> SessionIdentity {
        SessionIdentity {
            parent: "test-parent".to_string(),
            conversation: format!("test-parent:conv:{conv}"),
        }
    }

    #[test]
    fn same_hash_emits_no_event() {
        let state = make_state();
        let body = anthropic_body("sys-A", json!([]), vec!["m1"]);
        let h = compute_structural_hash(&body, ApiKind::Anthropic);
        let id = identity("sess");
        observe_drift(&state, &id, h.clone());
        observe_drift(&state, &id, h.clone());
        let caches = state.cache.lock().unwrap();
        assert_eq!(caches.0.len(), 1);
        assert_eq!(caches.0.peek(id.conversation.as_str()), Some(&h));
    }

    #[test]
    fn system_drift_detected_with_correct_dim() {
        let state = make_state();
        let h1 = compute_structural_hash(
            &anthropic_body("sys-A", json!([]), vec!["m1"]),
            ApiKind::Anthropic,
        );
        let h2 = compute_structural_hash(
            &anthropic_body("sys-B", json!([]), vec!["m1"]),
            ApiKind::Anthropic,
        );
        assert_ne!(h1.system, h2.system);
        assert_eq!(h1.tools, h2.tools);
        assert_eq!(h1.early_messages, h2.early_messages);
        assert_eq!(drift_dims(&h1, &h2), "system");
        let id = identity("sess");
        observe_drift(&state, &id, h1);
        observe_drift(&state, &id, h2);
    }

    #[test]
    fn tools_drift_detected_with_correct_dim() {
        let h1 = compute_structural_hash(
            &anthropic_body("sys", json!([{"name": "a"}]), vec!["m1"]),
            ApiKind::Anthropic,
        );
        let h2 = compute_structural_hash(
            &anthropic_body("sys", json!([{"name": "b"}]), vec!["m1"]),
            ApiKind::Anthropic,
        );
        assert_eq!(h1.system, h2.system);
        assert_ne!(h1.tools, h2.tools);
        assert_eq!(h1.early_messages, h2.early_messages);
        assert_eq!(drift_dims(&h1, &h2), "tools");
    }

    #[test]
    fn early_messages_drift_detected_with_correct_dim() {
        let h1 = compute_structural_hash(
            &anthropic_body("sys", json!([]), vec!["m1"]),
            ApiKind::Anthropic,
        );
        let h2 = compute_structural_hash(
            &anthropic_body("sys", json!([]), vec!["DIFFERENT"]),
            ApiKind::Anthropic,
        );
        assert_eq!(h1.system, h2.system);
        assert_eq!(h1.tools, h2.tools);
        assert_ne!(h1.early_messages, h2.early_messages);
        assert_eq!(drift_dims(&h1, &h2), "early_messages");
    }

    #[test]
    fn multi_dim_drift_lists_all_changed_dims() {
        let h1 = compute_structural_hash(
            &anthropic_body("sys-A", json!([{"name": "a"}]), vec!["m1"]),
            ApiKind::Anthropic,
        );
        let h2 = compute_structural_hash(
            &anthropic_body("sys-B", json!([{"name": "b"}]), vec!["X"]),
            ApiKind::Anthropic,
        );
        assert_eq!(drift_dims(&h1, &h2), "system,tools,early_messages");
    }

    #[test]
    fn lru_evicts_at_capacity() {
        let state = DriftState::new(2);
        let h = compute_structural_hash(
            &anthropic_body("s", json!([]), vec!["m"]),
            ApiKind::Anthropic,
        );
        observe_drift(&state, &identity("s1"), h.clone());
        observe_drift(&state, &identity("s2"), h.clone());
        observe_drift(&state, &identity("s3"), h);
        let caches = state.cache.lock().unwrap();
        assert_eq!(caches.0.len(), 2);
        assert!(!caches.0.contains(identity("s1").conversation.as_str()));
        assert!(caches.0.contains(identity("s2").conversation.as_str()));
        assert!(caches.0.contains(identity("s3").conversation.as_str()));
    }

    #[test]
    fn does_not_mutate_input() {
        let body = anthropic_body(
            "sys",
            json!([{"name": "t1", "input_schema": {"type": "object"}}]),
            vec!["m1", "m2", "m3", "m4"],
        );
        let original_bytes = serde_json::to_vec(&body).expect("serialize");
        let _ = compute_structural_hash(&body, ApiKind::Anthropic);
        let _ = compute_structural_hash(&body, ApiKind::OpenAiChat);
        let _ = compute_structural_hash(&body, ApiKind::OpenAiResponses);
        let after_bytes = serde_json::to_vec(&body).expect("re-serialize");
        assert_eq!(original_bytes, after_bytes);
    }

    #[test]
    fn session_key_uses_tklite_session_key() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-tklite-session-key",
            "codex:opaque-session-key".parse().unwrap(),
        );
        headers.insert("x-request-id", "req-abc123".parse().unwrap());
        let body = anthropic_body("sys", json!([]), vec!["hi"]);
        let id = derive_session_key(&headers, &body, ApiKind::Anthropic);
        assert_eq!(id.parent, "tklite:codex:opaque-session-key");
        assert!(
            id.conversation
                .starts_with("tklite:codex:opaque-session-key:conv:")
        );
    }

    #[test]
    fn session_key_prefers_claude_code_session_id() {
        let mut headers = HeaderMap::new();
        headers.insert("x-claude-code-session-id", "cc-sess-0123".parse().unwrap());
        headers.insert("x-tklite-session-key", "codex:opaque".parse().unwrap());
        headers.insert("x-request-id", "req-abc123".parse().unwrap());
        let body = anthropic_body("sys", json!([]), vec!["hi"]);
        let id = derive_session_key(&headers, &body, ApiKind::Anthropic);
        assert_eq!(id.parent, "claude-code:cc-sess-0123");
        assert!(
            id.conversation
                .starts_with("claude-code:cc-sess-0123:conv:")
        );
    }

    #[test]
    fn session_key_hashes_request_id_even_with_empty_tklite() {
        let body = anthropic_body("sys", json!([]), vec!["hi"]);
        for tklite in [None, Some("   ")] {
            let mut headers = HeaderMap::new();
            if let Some(value) = tklite {
                headers.insert("x-tklite-session-key", value.parse().unwrap());
            }
            headers.insert("x-request-id", "req-abc123".parse().unwrap());
            let id = derive_session_key(&headers, &body, ApiKind::Anthropic);
            assert!(id.parent.starts_with("request:"), "{tklite:?}");
            assert!(!id.parent.contains("req-abc123"), "{tklite:?}");
        }
    }

    #[test]
    fn session_key_ignores_unrelated_headers_and_falls_back_to_anonymous() {
        let mut unrelated = HeaderMap::new();
        unrelated.insert(
            "x-api-key",
            "sk-very-private-api-key-12345".parse().unwrap(),
        );
        unrelated.insert(
            "x-headroom-session-id",
            "user-session-abc123".parse().unwrap(),
        );
        let body = anthropic_body("sys", json!([]), vec!["hi"]);
        for headers in [unrelated, HeaderMap::new()] {
            let id = derive_session_key(&headers, &body, ApiKind::Anthropic);
            assert_eq!(id.parent, "anonymous", "{headers:?}");
        }
    }

    // --- 会话隔离：判别器 + 两级 observe ---

    fn anthropic_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-tklite-session-key", "parent-bucket".parse().unwrap());
        headers
    }

    #[test]
    fn same_parent_different_first_messages_produce_different_identities() {
        let headers = anthropic_headers();
        let a = anthropic_body("sys", json!([]), vec!["hello A"]);
        let b = anthropic_body("sys", json!([]), vec!["hello B"]);
        let ida = derive_session_key(&headers, &a, ApiKind::Anthropic);
        let idb = derive_session_key(&headers, &b, ApiKind::Anthropic);
        assert_eq!(ida.parent, idb.parent);
        assert_ne!(ida.conversation, idb.conversation);
    }

    #[test]
    fn same_parent_different_models_produce_different_identities() {
        let headers = anthropic_headers();
        let mut a = anthropic_body("sys", json!([]), vec!["hi"]);
        let mut b = a.clone();
        a["model"] = json!("model-1");
        b["model"] = json!("model-2");
        let ida = derive_session_key(&headers, &a, ApiKind::Anthropic);
        let idb = derive_session_key(&headers, &b, ApiKind::Anthropic);
        assert_ne!(ida.conversation, idb.conversation);
    }

    #[test]
    fn appending_messages_or_changing_system_and_tools_preserves_identity() {
        let headers = anthropic_headers();
        for (a, b) in [
            (
                anthropic_body("sys", json!([]), vec!["hi"]),
                anthropic_body("sys", json!([]), vec!["hi", "more", "even more"]),
            ),
            (
                anthropic_body("sys-A", json!([{"name": "t1"}]), vec!["hi"]),
                anthropic_body("sys-B", json!([{"name": "t2"}]), vec!["hi"]),
            ),
        ] {
            assert_eq!(
                derive_session_key(&headers, &a, ApiKind::Anthropic).conversation,
                derive_session_key(&headers, &b, ApiKind::Anthropic).conversation
            );
        }
    }

    #[test]
    fn rewriting_first_message_produces_new_identity() {
        let headers = anthropic_headers();
        let a = anthropic_body("sys", json!([]), vec!["original question", "answer"]);
        let b = anthropic_body("sys", json!([]), vec!["[compacted summary]", "answer"]);
        assert_ne!(
            derive_session_key(&headers, &a, ApiKind::Anthropic).conversation,
            derive_session_key(&headers, &b, ApiKind::Anthropic).conversation
        );
    }

    #[test]
    fn relocating_cache_control_preserves_identity() {
        let headers = anthropic_headers();
        let a = json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}
            ]}],
        });
        let b = json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "hi"}
            ], "cache_control": {"type": "ephemeral"}}],
        });
        assert_eq!(
            derive_session_key(&headers, &a, ApiKind::Anthropic).conversation,
            derive_session_key(&headers, &b, ApiKind::Anthropic).conversation
        );
    }

    #[test]
    fn cache_control_inside_opaque_payload_changes_identity() {
        // `arguments` 是不透明用户负载：其中的 cache_control 是数据而非标记，
        // 必须参与身份计算。
        let headers = anthropic_headers();
        let a = json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "arguments": {"x": 1}}
            ]}],
        });
        let b = json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "arguments": {"x": 1, "cache_control": {}}}
            ]}],
        });
        assert_ne!(
            derive_session_key(&headers, &a, ApiKind::Anthropic).conversation,
            derive_session_key(&headers, &b, ApiKind::Anthropic).conversation
        );
    }

    #[test]
    fn reordering_json_keys_preserves_identity() {
        let headers = anthropic_headers();
        let a = json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi", "extra": {"a": 1, "b": 2}}],
        });
        let b = json!({
            "model": "m",
            "messages": [{"extra": {"b": 2, "a": 1}, "content": "hi", "role": "user"}],
        });
        assert_eq!(
            derive_session_key(&headers, &a, ApiKind::Anthropic).conversation,
            derive_session_key(&headers, &b, ApiKind::Anthropic).conversation
        );
    }

    #[test]
    fn reminder_content_churn_preserves_identity() {
        let headers = anthropic_headers();
        let a = json!({
            "model": "m",
            "messages": [{"role": "user", "content": "<system-reminder>\nCWD: /tmp/a\nDate: 2026-07-22\n</system-reminder>\nreal question"}],
        });
        let b = json!({
            "model": "m",
            "messages": [{"role": "user", "content": "<system-reminder>\nCWD: /other\nDate: 2026-07-23\n</system-reminder>\nreal question"}],
        });
        assert_eq!(
            derive_session_key(&headers, &a, ApiKind::Anthropic).conversation,
            derive_session_key(&headers, &b, ApiKind::Anthropic).conversation
        );
    }

    #[test]
    fn mask_reminders_handles_multiple_blocks_and_attributes() {
        let masked = mask_reminders_in_string(
            "a<system-reminder>x</system-reminder>b<system-reminder foo=\"bar\">y</system-reminder>c",
        );
        assert_eq!(
            masked,
            format!("a{REMINDER_PLACEHOLDER}b{REMINDER_PLACEHOLDER}c")
        );
    }

    #[test]
    fn mask_reminders_leaves_unterminated_block_as_is() {
        let s = "hello <system-reminder> never closed";
        assert_eq!(mask_reminders_in_string(s), s);
    }

    #[test]
    fn openai_chat_discriminator_skips_system_prefix() {
        let headers = anthropic_headers();
        let body = json!({
            "model": "gpt-x",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "developer", "content": "dev"},
                {"role": "user", "content": "first real"},
            ],
        });
        let msg = first_conversation_message(&body, ApiKind::OpenAiChat).unwrap();
        assert_eq!(msg["content"], json!("first real"));
        let id = derive_session_key(&headers, &body, ApiKind::OpenAiChat);
        assert!(id.conversation.contains(":conv:"));
    }

    #[test]
    fn test_openai_responses_instructions_precedence() {
        // 测试优先级：instructions > developer > messages

        // 1. instructions 存在时，优先使用 instructions
        let body_with_instructions = json!({
            "model": "gpt-5.4",
            "instructions": "canonical system",
            "tools": [],
            "input": [
                {"role": "developer", "content": "system A"},
                {"role": "user", "content": "hello"}
            ]
        });
        let body_with_instructions2 = json!({
            "model": "gpt-5.4",
            "instructions": "canonical system",
            "tools": [],
            "input": [
                {"role": "developer", "content": "system B"},
                {"role": "user", "content": "hello"}
            ]
        });
        let h1 = compute_structural_hash(&body_with_instructions, ApiKind::OpenAiResponses);
        let h2 = compute_structural_hash(&body_with_instructions2, ApiKind::OpenAiResponses);
        // developer 不同，但 instructions 相同，system hash 应相同
        assert_eq!(h1.system, h2.system);

        // 2. instructions 不同时，system hash 不同
        let body_different_instructions = json!({
            "model": "gpt-4",
            "instructions": "be verbose",
            "tools": [],
            "input": [
                {"type": "message", "role": "user", "content": "hello"},
            ],
        });
        let h3 = compute_structural_hash(&body_with_instructions, ApiKind::OpenAiResponses);
        let h4 = compute_structural_hash(&body_different_instructions, ApiKind::OpenAiResponses);
        assert_ne!(h3.system, h4.system);

        // 3. 无 instructions 时，使用 developer input
        let body_no_instructions = json!({
            "model": "gpt-5.4",
            "tools": [],
            "input": [
                {"role": "developer", "content": "system A"},
                {"role": "user", "content": "hello"}
            ]
        });
        let body_no_instructions2 = json!({
            "model": "gpt-5.4",
            "tools": [],
            "input": [
                {"role": "developer", "content": "system B"},
                {"role": "user", "content": "hello"}
            ]
        });
        let h5 = compute_structural_hash(&body_no_instructions, ApiKind::OpenAiResponses);
        let h6 = compute_structural_hash(&body_no_instructions2, ApiKind::OpenAiResponses);
        assert_ne!(h5.system, h6.system);

        // 4. 回退到 messages（无 input）
        let body_messages = json!({
            "model": "gpt-x",
            "messages": [
                {"role": "developer", "content": "dev"},
                {"role": "user", "content": "first real"},
            ],
        });
        let msg = first_conversation_message(&body_messages, ApiKind::OpenAiResponses).unwrap();
        assert_eq!(msg["content"], json!("first real"));

        // 5. 跳过无 role 项
        let body_skip_roleless = json!({
            "model": "gpt-x",
            "input": [
                {"type": "function_call_output", "call_id": "c1", "output": "x"},
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "first real"},
            ],
        });
        let msg2 =
            first_conversation_message(&body_skip_roleless, ApiKind::OpenAiResponses).unwrap();
        assert_eq!(msg2["content"], json!("first real"));
    }

    #[test]
    fn test_openai_responses_instructions_blank_fallback() {
        // 测试 null/empty/whitespace instructions 回退到 developer
        struct Case {
            name: &'static str,
            instructions: Value,
            expect_different_system: bool,
        }

        let cases = vec![
            Case {
                name: "null instructions",
                instructions: json!(null),
                expect_different_system: true,
            },
            Case {
                name: "empty instructions",
                instructions: json!(""),
                expect_different_system: true,
            },
            Case {
                name: "whitespace instructions",
                instructions: json!(" \n"),
                expect_different_system: true,
            },
        ];

        for case in cases {
            let body_a = json!({
                "model": "gpt-5.4",
                "instructions": case.instructions,
                "tools": [],
                "input": [
                    {"role": "developer", "content": [{"type": "input_text", "text": "system A"}]},
                    {"role": "user", "content": "hello"}
                ]
            });
            let body_b = json!({
                "model": "gpt-5.4",
                "instructions": case.instructions,
                "tools": [],
                "input": [
                    {"role": "developer", "content": [{"type": "input_text", "text": "system B"}]},
                    {"role": "user", "content": "hello"}
                ]
            });

            let h1 = compute_structural_hash(&body_a, ApiKind::OpenAiResponses);
            let h2 = compute_structural_hash(&body_b, ApiKind::OpenAiResponses);

            if case.expect_different_system {
                assert_ne!(h1.system, h2.system, "Failed at case: {}", case.name);
            } else {
                assert_eq!(h1.system, h2.system, "Failed at case: {}", case.name);
            }
        }
    }

    #[test]
    fn missing_model_and_message_use_sentinels_without_panicking() {
        let headers = anthropic_headers();
        let body = json!({"system": "only system"});
        let id = derive_session_key(&headers, &body, ApiKind::Anthropic);
        assert!(id.conversation.starts_with("tklite:parent-bucket:conv:"));
    }

    #[test]
    fn alternating_conversations_do_not_cross_compare() {
        // 一个父级 bucket 下的两个会话，交替轮次使用不同的 system prompt。
        // 各自维护自己的基线，因此会话级缓存从不将 A 与 B 比较。
        // 父级缓存报告真正的 system 更替——这是该设计保留可见的剩余信号。
        let state = make_state();
        let ida = identity("A");
        let idb = identity("B");
        let ha1 = compute_structural_hash(
            &anthropic_body("sys-A", json!([]), vec!["a1"]),
            ApiKind::Anthropic,
        );
        let hb1 = compute_structural_hash(
            &anthropic_body("sys-B", json!([]), vec!["b1"]),
            ApiKind::Anthropic,
        );
        let ha2 = compute_structural_hash(
            &anthropic_body("sys-A", json!([]), vec!["a1", "a2"]),
            ApiKind::Anthropic,
        );
        observe_drift(&state, &ida, ha1);
        observe_drift(&state, &idb, hb1);
        observe_drift(&state, &ida, ha2.clone());
        let caches = state.cache.lock().unwrap();
        assert_eq!(caches.0.len(), 2);
        assert_eq!(caches.0.peek(ida.conversation.as_str()), Some(&ha2));
    }

    #[test]
    fn identity_rotation_with_same_system_tools_keeps_parent_baseline() {
        // 压缩重写首条消息：会话键轮换，但 system/tools 不变，
        // 因此父级基线不得报告漂移，且必须跟随轮换后的身份。
        let state = make_state();
        let h1 = compute_structural_hash(
            &anthropic_body("sys", json!([]), vec!["original"]),
            ApiKind::Anthropic,
        );
        let h2 = compute_structural_hash(
            &anthropic_body("sys", json!([]), vec!["[summary]", "turn-2"]),
            ApiKind::Anthropic,
        );
        let id1 = identity("conv-1");
        let id2 = SessionIdentity {
            parent: id1.parent.clone(),
            conversation: "test-parent:conv:rotated".to_string(),
        };
        observe_drift(&state, &id1, h1);
        observe_drift(&state, &id2, h2);
        let caches = state.cache.lock().unwrap();
        let parent = caches.1.peek(&id1.parent).unwrap();
        assert_eq!(
            parent.system,
            compute_structural_hash(
                &anthropic_body("sys", json!([]), vec!["[summary]", "turn-2"]),
                ApiKind::Anthropic,
            )
            .system
        );
    }

    #[test]
    fn identity_rotation_with_system_change_updates_parent_baseline() {
        let state = make_state();
        let h1 = compute_structural_hash(
            &anthropic_body("sys-old", json!([]), vec!["original"]),
            ApiKind::Anthropic,
        );
        let h2 = compute_structural_hash(
            &anthropic_body("sys-new", json!([]), vec!["[summary]"]),
            ApiKind::Anthropic,
        );
        let id1 = identity("conv-1");
        let id2 = SessionIdentity {
            parent: id1.parent.clone(),
            conversation: "test-parent:conv:rotated".to_string(),
        };
        observe_drift(&state, &id1, h1);
        observe_drift(&state, &id2, h2.clone());
        let caches = state.cache.lock().unwrap();
        let parent = caches.1.peek(&id1.parent).unwrap();
        assert_eq!(parent.system, h2.system);
    }

    /// 各协议 system 抽取轴：改 system 只动 system 维度，early_messages 不受影响。
    #[test]
    fn system_axis_extraction_per_protocol() {
        struct Case {
            name: &'static str,
            kind: ApiKind,
            body_a: Value,
            body_b: Value,
        }

        let cases = vec![
            Case {
                name: "chat: 首条 system message",
                kind: ApiKind::OpenAiChat,
                body_a: json!({
                    "model": "gpt-4",
                    "messages": [
                        {"role": "system", "content": "you are a helpful assistant"},
                        {"role": "user", "content": "hi"},
                    ],
                    "tools": [],
                }),
                body_b: json!({
                    "model": "gpt-4",
                    "messages": [
                        {"role": "system", "content": "you are a different assistant"},
                        {"role": "user", "content": "hi"},
                    ],
                    "tools": [],
                }),
            },
            Case {
                name: "responses: instructions",
                kind: ApiKind::OpenAiResponses,
                body_a: json!({
                    "model": "gpt-4",
                    "instructions": "be brief",
                    "tools": [],
                    "input": [{"type": "message", "role": "user", "content": "hello"}],
                }),
                body_b: json!({
                    "model": "gpt-4",
                    "instructions": "be verbose",
                    "tools": [],
                    "input": [{"type": "message", "role": "user", "content": "hello"}],
                }),
            },
            Case {
                name: "responses: developer + legacy system",
                kind: ApiKind::OpenAiResponses,
                body_a: json!({
                    "model": "gpt-5.4",
                    "tools": [],
                    "input": [
                        {"role": "developer", "content": "system A"},
                        {"role": "system", "content": "legacy system A"},
                        {"role": "user", "content": "hello"}
                    ]
                }),
                body_b: json!({
                    "model": "gpt-5.4",
                    "tools": [],
                    "input": [
                        {"role": "developer", "content": "system B"},
                        {"role": "system", "content": "legacy system B"},
                        {"role": "user", "content": "hello"}
                    ]
                }),
            },
            Case {
                name: "responses: messages 回退",
                kind: ApiKind::OpenAiResponses,
                body_a: json!({
                    "model": "gpt-5.4",
                    "tools": [],
                    "messages": [
                        {"role": "developer", "content": "system A"},
                        {"role": "user", "content": "hello"}
                    ]
                }),
                body_b: json!({
                    "model": "gpt-5.4",
                    "tools": [],
                    "messages": [
                        {"role": "developer", "content": "system B"},
                        {"role": "user", "content": "hello"}
                    ]
                }),
            },
        ];

        for case in &cases {
            let h1 = compute_structural_hash(&case.body_a, case.kind);
            let h2 = compute_structural_hash(&case.body_b, case.kind);
            assert_ne!(h1.system, h2.system, "{}", case.name);
            assert_eq!(h1.early_messages, h2.early_messages, "{}", case.name);
        }
    }

    #[test]
    fn test_early_message_item_hashes() {
        // 测试 12 位 hex 前缀格式
        let body = anthropic_body("sys", json!([]), vec!["hello", "world"]);
        let messages = extract_early_messages(&body, ApiKind::Anthropic);
        let hashes = early_message_item_hashes(messages.as_deref());
        assert_eq!(hashes.len(), 2);
        for prefix in &hashes {
            assert_eq!(prefix.len(), 12, "each prefix must be exactly 12 hex chars");
            assert!(
                prefix
                    .chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, 'a'..='f')),
                "prefix must be lowercase hex: {prefix}"
            );
        }

        // 测试通过 compute_structural_hash 也符合规范
        let h = compute_structural_hash(
            &anthropic_body("sys", json!([]), vec!["a", "b", "c"]),
            ApiKind::Anthropic,
        );
        assert_eq!(h.early_message_item_hashes.len(), 3);
        for prefix in &h.early_message_item_hashes {
            assert_eq!(prefix.len(), 12, "each prefix must be exactly 12 hex chars");
            assert!(
                prefix
                    .chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, 'a'..='f')),
                "prefix must be lowercase hex: {prefix}"
            );
        }

        // 测试位置识别：变化位置的 hash 不同
        let before_body = anthropic_body("sys", json!([]), vec!["first", "second", "third"]);
        let after_body = anthropic_body("sys", json!([]), vec!["first", "changed", "third"]);
        let before = extract_early_messages(&before_body, ApiKind::Anthropic);
        let after = extract_early_messages(&after_body, ApiKind::Anthropic);

        let previous = early_message_item_hashes(before.as_deref());
        let current = early_message_item_hashes(after.as_deref());

        assert_eq!(previous.len(), 3);
        assert_eq!(current.len(), 3);
        assert_eq!(previous[0], current[0], "first unchanged");
        assert_ne!(previous[1], current[1], "second changed");
        assert_eq!(previous[2], current[2], "third unchanged");
    }

    #[test]
    fn test_early_messages_window_behavior() {
        // 测试 8 条上限
        let h1 = compute_structural_hash(
            &anthropic_body(
                "s",
                json!([]),
                vec!["a", "b", "c", "d", "e", "f", "g", "h", "i"],
            ),
            ApiKind::Anthropic,
        );
        // 只修改第 9 条消息不能使 early_messages 漂移
        let h2 = compute_structural_hash(
            &anthropic_body(
                "s",
                json!([]),
                vec!["a", "b", "c", "d", "e", "f", "g", "h", "DIFFERENT"],
            ),
            ApiKind::Anthropic,
        );
        assert_eq!(
            h1.early_messages, h2.early_messages,
            "9th message outside window"
        );

        // 但修改第 1 条消息必须使其漂移
        let h3 = compute_structural_hash(
            &anthropic_body(
                "s",
                json!([]),
                vec!["DIFFERENT", "b", "c", "d", "e", "f", "g", "h", "i"],
            ),
            ApiKind::Anthropic,
        );
        assert_ne!(
            h1.early_messages, h3.early_messages,
            "1st message inside window"
        );
    }

    #[test]
    fn first_early_message_difference_reports_changed_item() {
        let previous = compute_structural_hash(
            &anthropic_body("sys", json!([]), vec!["one", "two", "three"]),
            ApiKind::Anthropic,
        );
        let current = compute_structural_hash(
            &anthropic_body("sys", json!([]), vec!["one", "changed", "three"]),
            ApiKind::Anthropic,
        );

        let difference = first_early_message_difference(&previous, &current).unwrap();
        assert_eq!(difference.index, 1);
        assert_eq!(
            difference.previous_hash,
            Some(previous.early_message_item_hashes[1].clone())
        );
        assert_eq!(
            difference.current_hash,
            Some(current.early_message_item_hashes[1].clone())
        );
    }

    #[test]
    fn first_early_message_difference_reports_missing_previous_item() {
        let previous = compute_structural_hash(
            &anthropic_body("sys", json!([]), vec!["one"]),
            ApiKind::Anthropic,
        );
        let current = compute_structural_hash(
            &anthropic_body("sys", json!([]), vec!["one", "two"]),
            ApiKind::Anthropic,
        );

        let difference = first_early_message_difference(&previous, &current).unwrap();
        assert_eq!(difference.index, 1);
        assert_eq!(difference.previous_hash, None);
        assert_eq!(
            difference.current_hash,
            Some(current.early_message_item_hashes[1].clone())
        );
    }

    #[test]
    fn test_ancillary_request_detection() {
        struct Case {
            name: &'static str,
            body: Value,
            kind: ApiKind,
            expect_ancillary: bool,
        }

        let cases = vec![
            Case {
                name: "空tools+单消息",
                body: json!({
                    "model": "claude-3-5-sonnet-20241022",
                    "system": "you are an assistant",
                    "tools": [],
                    "messages": [{"role": "user", "content": "Write the title"}],
                }),
                kind: ApiKind::Anthropic,
                expect_ancillary: true,
            },
            Case {
                name: "有tools非附属",
                body: json!({
                    "model": "claude-3-5-sonnet-20241022",
                    "system": "you are an assistant",
                    "tools": [{"name": "bash"}],
                    "messages": [
                        {"role": "user", "content": "hi"},
                        {"role": "assistant", "content": "hello"}
                    ],
                }),
                kind: ApiKind::Anthropic,
                expect_ancillary: false,
            },
            Case {
                name: "空消息",
                body: json!({
                    "model": "claude-3-5-sonnet-20241022",
                    "system": "you are an assistant",
                    "tools": [],
                    "messages": [],
                }),
                kind: ApiKind::Anthropic,
                expect_ancillary: true,
            },
            Case {
                name: "Responses input回退",
                body: json!({
                    "model": "gpt-5.4",
                    "instructions": "be brief",
                    "tools": [],
                    "input": [{"role": "user", "content": "Write the title"}],
                }),
                kind: ApiKind::OpenAiResponses,
                expect_ancillary: true,
            },
            Case {
                name: "tools缺失",
                body: json!({
                    "model": "claude-3-5-sonnet-20241022",
                    "system": "you are an assistant",
                    "messages": [{"role": "user", "content": "hi"}],
                }),
                kind: ApiKind::Anthropic,
                expect_ancillary: true,
            },
            Case {
                name: "Chat system前缀",
                body: json!({
                    "model": "gpt-4",
                    "messages": [
                        {"role": "system", "content": "be brief"},
                        {"role": "user", "content": "Write the title"}
                    ],
                    "tools": [],
                }),
                kind: ApiKind::OpenAiChat,
                expect_ancillary: true,
            },
            Case {
                name: "Responses developer前缀",
                body: json!({
                    "model": "gpt-5.4",
                    "tools": [],
                    "input": [
                        {"role": "developer", "content": "system"},
                        {"role": "user", "content": "Write the title"}
                    ],
                }),
                kind: ApiKind::OpenAiResponses,
                expect_ancillary: true,
            },
            Case {
                name: "tools为null",
                body: json!({
                    "model": "claude-3-5-sonnet-20241022",
                    "system": "you are an assistant",
                    "tools": null,
                    "messages": [{"role": "user", "content": "hi"}],
                }),
                kind: ApiKind::Anthropic,
                expect_ancillary: true,
            },
        ];

        for case in cases {
            assert_eq!(
                is_ancillary_request(&case.body, case.kind),
                case.expect_ancillary,
                "Failed at case: {}",
                case.name
            );
        }
    }

    #[test]
    fn system_and_early_hashes_ignore_object_key_order() {
        let a = json!({
            "model": "m",
            "system": [{"type": "text", "text": "hi", "extra": {"b": 2, "a": 1}}],
            "tools": [{"name": "bash", "input_schema": {"type": "object", "properties": {"z": {}, "a": {}}}}],
            "messages": [{"role": "user", "content": "x", "meta": {"b": 1, "a": 2}}],
        });
        let b = json!({
            "model": "m",
            "system": [{"extra": {"a": 1, "b": 2}, "text": "hi", "type": "text"}],
            "tools": [{"name": "bash", "input_schema": {"properties": {"a": {}, "z": {}}, "type": "object"}}],
            "messages": [{"meta": {"a": 2, "b": 1}, "content": "x", "role": "user"}],
        });
        let ha = compute_structural_hash(&a, ApiKind::Anthropic);
        let hb = compute_structural_hash(&b, ApiKind::Anthropic);
        assert_eq!(ha.system, hb.system);
        assert_eq!(ha.tools, hb.tools);
        assert_eq!(ha.early_messages, hb.early_messages);
        assert_eq!(ha.early_message_item_hashes, hb.early_message_item_hashes);
    }

    #[test]
    fn maybe_observe_disabled_is_noop() {
        let state = make_state();
        let headers = anthropic_headers();
        let body = anthropic_body("sys", json!([{"name": "bash"}]), vec!["hi", "more"]);
        let before = serde_json::to_vec(&body).unwrap();
        maybe_observe_request_drift_with(
            false,
            &state,
            &headers,
            &body,
            ApiKind::Anthropic,
            None,
            DriftObserveOptions::default(),
        );
        assert_eq!(state.cache.lock().unwrap().0.len(), 0);
        assert_eq!(serde_json::to_vec(&body).unwrap(), before);
    }

    #[test]
    fn maybe_observe_skips_ancillary() {
        let state = make_state();
        let headers = anthropic_headers();
        let body = json!({
            "model": "claude-3-5-sonnet-20241022",
            "system": "you are an assistant",
            "tools": [],
            "messages": [{"role": "user", "content": "Write the title"}],
        });
        let before = serde_json::to_vec(&body).unwrap();
        maybe_observe_request_drift_with(
            true,
            &state,
            &headers,
            &body,
            ApiKind::Anthropic,
            None,
            DriftObserveOptions::default(),
        );
        assert_eq!(state.cache.lock().unwrap().0.len(), 0);
        assert_eq!(serde_json::to_vec(&body).unwrap(), before);
    }

    #[test]
    fn maybe_observe_records_and_does_not_mutate() {
        let state = make_state();
        let headers = anthropic_headers();
        let body = anthropic_body("sys", json!([{"name": "bash"}]), vec!["hi", "more"]);
        let before = serde_json::to_vec(&body).unwrap();
        maybe_observe_request_drift_with(
            true,
            &state,
            &headers,
            &body,
            ApiKind::Anthropic,
            None,
            DriftObserveOptions::default(),
        );
        assert_eq!(state.cache.lock().unwrap().0.len(), 1);
        maybe_observe_request_drift_with(
            true,
            &state,
            &headers,
            &body,
            ApiKind::Anthropic,
            None,
            DriftObserveOptions::default(),
        );
        assert_eq!(state.cache.lock().unwrap().0.len(), 1);
        assert_eq!(serde_json::to_vec(&body).unwrap(), before);
    }

    #[test]
    fn session_key_falls_back_to_metadata_user_id() {
        let headers = HeaderMap::new();
        let body = json!({
            "model": "m",
            "metadata": {"user_id": "user_x_session_0123abcd-ef01-2345-6789-abcdef012345"},
            "messages": [{"role": "user", "content": "hi"}],
        });
        let id = derive_session_key(&headers, &body, ApiKind::Anthropic);
        assert_eq!(
            id.parent,
            "claude-code:0123abcd-ef01-2345-6789-abcdef012345"
        );
        assert!(is_stable_parent_bucket(&id.parent));
    }

    #[test]
    fn maybe_observe_skips_ephemeral_parent_without_baseline() {
        let state = make_state();
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", "req-only".parse().unwrap());
        let body = anthropic_body("sys", json!([{"name": "bash"}]), vec!["hi", "more"]);
        maybe_observe_request_drift_with(
            true,
            &state,
            &headers,
            &body,
            ApiKind::Anthropic,
            None,
            DriftObserveOptions::default(),
        );
        assert_eq!(state.cache.lock().unwrap().0.len(), 0);
        assert_eq!(state.cache.lock().unwrap().1.len(), 0);
        assert!(state.unstable_parent_skips.load(Ordering::Relaxed) >= 1);
    }

    #[test]
    fn tools_description_soft_dim_does_not_affect_parent_tools_hash() {
        let body_a = anthropic_body(
            "sys",
            json!([{"name": "bash", "description": "old", "input_schema": {"type": "object"}}]),
            vec!["m1", "m2"],
        );
        let body_b = anthropic_body(
            "sys",
            json!([{"name": "bash", "description": "new", "input_schema": {"type": "object"}}]),
            vec!["m1", "m2"],
        );
        let opts = DriftObserveOptions {
            tools_description: true,
        };
        let ha = compute_structural_hash_with(&body_a, ApiKind::Anthropic, opts);
        let hb = compute_structural_hash_with(&body_b, ApiKind::Anthropic, opts);
        assert_eq!(
            ha.tools, hb.tools,
            "parent tools fingerprint ignores description"
        );
        assert_ne!(ha.tools_description, hb.tools_description);
        assert!(drift_dims(&ha, &hb).contains("tools_description"));
        assert!(!drift_dims(&ha, &hb).contains("tools,") && drift_dims(&ha, &hb) != "tools");
    }

    #[test]
    fn observe_cache_usage_pops_pending_after_parent_drift() {
        let state = make_state();
        let id = identity("sess");
        let h1 = compute_structural_hash(
            &anthropic_body("sys-A", json!([]), vec!["m1"]),
            ApiKind::Anthropic,
        );
        let h2 = compute_structural_hash(
            &anthropic_body("sys-B", json!([]), vec!["m1"]),
            ApiKind::Anthropic,
        );
        assert!(!observe_drift(&state, &id, h1));
        assert!(observe_drift(&state, &id, h2));
        assert!(state.cache.lock().unwrap().2.contains(&id.parent));
        observe_cache_usage(&state, &id.parent, 0, 120);
        assert!(!state.cache.lock().unwrap().2.contains(&id.parent));
        // second call is no-op
        observe_cache_usage(&state, &id.parent, 0, 120);
    }

    #[test]
    fn maybe_observe_returns_parent_only_when_pending_written() {
        let state = make_state();
        let headers = anthropic_headers();
        let body1 = anthropic_body("sys-A", json!([{"name": "bash"}]), vec!["hi", "more"]);
        let body2 = anthropic_body("sys-B", json!([{"name": "bash"}]), vec!["hi", "more"]);
        // seed: no parent WARN → None (do not wire usage tap)
        assert!(
            maybe_observe_request_drift_with(
                true,
                &state,
                &headers,
                &body1,
                ApiKind::Anthropic,
                None,
                DriftObserveOptions::default()
            )
            .is_none()
        );
        // unchanged: None
        assert!(
            maybe_observe_request_drift_with(
                true,
                &state,
                &headers,
                &body1,
                ApiKind::Anthropic,
                None,
                DriftObserveOptions::default()
            )
            .is_none()
        );
        // parent system drift: Some(parent)
        let parent = maybe_observe_request_drift_with(
            true,
            &state,
            &headers,
            &body2,
            ApiKind::Anthropic,
            None,
            DriftObserveOptions::default(),
        );
        assert!(parent.is_some());
        assert!(is_stable_parent_bucket(parent.as_deref().unwrap()));
        assert!(
            state
                .cache
                .lock()
                .unwrap()
                .2
                .contains(parent.as_ref().unwrap())
        );
    }

    #[test]
    fn observe_cache_usage_emits_even_when_called_back_to_back() {
        // Regression: must not pop pending then rate-limit-drop the correlated log.
        let state = make_state();
        let id = identity("sess-rapid");
        let h1 = compute_structural_hash(
            &anthropic_body("sys-A", json!([]), vec!["m1"]),
            ApiKind::Anthropic,
        );
        let h2 = compute_structural_hash(
            &anthropic_body("sys-B", json!([]), vec!["m1"]),
            ApiKind::Anthropic,
        );
        let h3 = compute_structural_hash(
            &anthropic_body("sys-C", json!([]), vec!["m1"]),
            ApiKind::Anthropic,
        );
        observe_drift(&state, &id, h1);
        observe_drift(&state, &id, h2);
        observe_cache_usage(&state, &id.parent, 0, 10);
        assert!(!state.cache.lock().unwrap().2.contains(&id.parent));
        // immediate second parent drift + correlate must still consume pending
        observe_drift(&state, &id, h3);
        assert!(state.cache.lock().unwrap().2.contains(&id.parent));
        observe_cache_usage(&state, &id.parent, 5, 0);
        assert!(!state.cache.lock().unwrap().2.contains(&id.parent));
    }

    // ── Phase 4 回归护栏：流式无克隆哈希与原 clone+sort+to_vec 逐字节一致 ──

    fn oracle_hash_value(value: &Value) -> [u8; 32] {
        let bytes = serde_json::to_vec(value).unwrap_or_default();
        let digest = Sha256::digest(&bytes);
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }

    fn oracle_compute_structural_hash_with(
        body: &Value,
        kind: ApiKind,
        options: DriftObserveOptions,
    ) -> StructuralHash {
        let mut sys = match kind {
            ApiKind::Anthropic => body.get("system").cloned().unwrap_or(Value::Null),
            ApiKind::OpenAiChat => body
                .get("messages")
                .and_then(|v| v.as_array())
                .and_then(|arr| {
                    arr.iter().find(|m| {
                        m.get("role")
                            .and_then(|r| r.as_str())
                            .is_some_and(is_openai_system_role)
                    })
                })
                .and_then(|m| m.get("content").cloned())
                .unwrap_or(Value::Null),
            ApiKind::OpenAiResponses => {
                let instr = body.get("instructions").and_then(|v| match v {
                    Value::Null => None,
                    Value::String(s) if s.trim().is_empty() => None,
                    _ => Some(v.clone()),
                });
                instr
                    .or_else(|| {
                        ["input", "messages"].into_iter().find_map(|key| {
                            body.get(key)
                                .and_then(Value::as_array)
                                .and_then(|arr| {
                                    arr.iter().find(|item| {
                                        item.get("role")
                                            .and_then(Value::as_str)
                                            .is_some_and(is_openai_system_role)
                                    })
                                })
                                .and_then(|item| item.get("content").cloned())
                        })
                    })
                    .unwrap_or(Value::Null)
            }
        };
        sort_schema_keys_recursive(&mut sys);
        let system = oracle_hash_value(&sys);

        let tools_val = body.get("tools").cloned().unwrap_or(Value::Null);
        let tools = match tools_val.as_array() {
            None => oracle_hash_value(&Value::Null),
            Some(tools_arr) => {
                let mut fps: Vec<Value> = tools_arr
                    .iter()
                    .map(|tool| {
                        if let Some(func) = tool.get("function") {
                            let mut map = serde_json::Map::new();
                            map.insert(
                                "type".to_string(),
                                tool.get("type").cloned().unwrap_or(Value::Null),
                            );
                            map.insert(
                                "name".to_string(),
                                func.get("name").cloned().unwrap_or(Value::Null),
                            );
                            map.insert(
                                "parameters".to_string(),
                                func.get("parameters").cloned().unwrap_or(Value::Null),
                            );
                            Value::Object(map)
                        } else {
                            let mut map = serde_json::Map::new();
                            map.insert(
                                "type".to_string(),
                                tool.get("type").cloned().unwrap_or(Value::Null),
                            );
                            map.insert(
                                "name".to_string(),
                                tool.get("name").cloned().unwrap_or(Value::Null),
                            );
                            let schema = tool
                                .get("parameters")
                                .or_else(|| tool.get("input_schema"))
                                .cloned()
                                .unwrap_or(Value::Null);
                            map.insert("schema".to_string(), schema);
                            Value::Object(map)
                        }
                    })
                    .collect();
                for fp in &mut fps {
                    let has_params = fp.as_object().is_some_and(|m| m.contains_key("parameters"));
                    let has_schema = fp.as_object().is_some_and(|m| m.contains_key("schema"));
                    let schema = if has_params {
                        fp.get_mut("parameters")
                    } else if has_schema {
                        fp.get_mut("schema")
                    } else {
                        fp.get_mut("input_schema")
                    };
                    if let Some(s) = schema {
                        sort_schema_keys_recursive(s);
                    }
                }
                fps.sort_by(|a, b| {
                    let name_a = a.get("name").and_then(Value::as_str).unwrap_or("");
                    let name_b = b.get("name").and_then(Value::as_str).unwrap_or("");
                    let type_a = a.get("type").and_then(Value::as_str).unwrap_or("");
                    let type_b = b.get("type").and_then(Value::as_str).unwrap_or("");
                    let schema_a = a
                        .get("parameters")
                        .or_else(|| a.get("schema"))
                        .or_else(|| a.get("input_schema"));
                    let schema_b = b
                        .get("parameters")
                        .or_else(|| b.get("schema"))
                        .or_else(|| b.get("input_schema"));
                    name_a
                        .cmp(name_b)
                        .then_with(|| type_a.cmp(type_b))
                        .then_with(|| {
                            let ha = schema_a.map_or([0u8; 32], oracle_hash_value);
                            let hb = schema_b.map_or([0u8; 32], oracle_hash_value);
                            ha.cmp(&hb)
                        })
                });
                oracle_hash_value(&Value::Array(fps))
            }
        };

        let tools_description = if options.tools_description {
            Some(match tools_val.as_array() {
                None => oracle_hash_value(&Value::Null),
                Some(tools_arr) => {
                    let mut pairs: Vec<(String, String)> = tools_arr
                        .iter()
                        .map(|tool| {
                            let name = tool
                                .get("name")
                                .and_then(Value::as_str)
                                .or_else(|| {
                                    tool.get("function")
                                        .and_then(|f| f.get("name"))
                                        .and_then(Value::as_str)
                                })
                                .unwrap_or("")
                                .to_string();
                            let desc = tool
                                .get("description")
                                .and_then(Value::as_str)
                                .or_else(|| {
                                    tool.get("function")
                                        .and_then(|f| f.get("description"))
                                        .and_then(Value::as_str)
                                })
                                .unwrap_or("")
                                .to_string();
                            (name, desc)
                        })
                        .collect();
                    pairs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                    let mut hasher = Sha256::new();
                    for (name, desc) in pairs {
                        hasher.update(name.as_bytes());
                        hasher.update([0u8]);
                        hasher.update(desc.as_bytes());
                        hasher.update([0u8]);
                    }
                    let digest = hasher.finalize();
                    let mut out = [0u8; 32];
                    out.copy_from_slice(&digest);
                    out
                }
            })
        } else {
            None
        };

        let mut early_val = match messages_array(body, kind) {
            None => Value::Null,
            Some(messages) => {
                let early: Vec<Value> = match kind {
                    ApiKind::Anthropic => messages
                        .iter()
                        .take(EARLY_MESSAGES_WINDOW)
                        .cloned()
                        .collect(),
                    ApiKind::OpenAiChat | ApiKind::OpenAiResponses => messages
                        .iter()
                        .filter(|m| {
                            m.get("role")
                                .and_then(Value::as_str)
                                .is_none_or(|s| !is_openai_system_role(s))
                        })
                        .take(EARLY_MESSAGES_WINDOW)
                        .cloned()
                        .collect(),
                };
                Value::Array(early)
            }
        };
        sort_schema_keys_recursive(&mut early_val);
        let early_messages = oracle_hash_value(&early_val);
        let early_message_item_hashes = early_val.as_array().map_or_default(|items| {
            items
                .iter()
                .map(|v| hex_prefix(&oracle_hash_value(v), 6))
                .collect()
        });

        StructuralHash {
            system,
            tools,
            early_messages,
            early_message_item_hashes,
            tools_description,
        }
    }

    #[test]
    fn streaming_hash_matches_oracle_byte_for_byte_across_kinds_and_edges() {
        // 含 arbitrary_precision 浮点/大整数、转义字符、Unicode、逆序键、三种 tool 形态、
        // 缺失/非数组边界与 tools_description 开启。
        let arb_body: Value = serde_json::from_str(
            r#"{
                "system": [
                    {"z": 1.000, "a": 90071992547409931234567890, "text": "line1\n\"quote\"\t\\slash\\中文🚀", "flag": true, "nil": null}
                ],
                "tools": [
                    {
                        "type": "function",
                        "function": {
                            "name": "zeta",
                            "description": "desc z",
                            "parameters": {"z_prop": {"b": 0.10, "a": -0.0}, "a_prop": [1, 2.50, {"y": 1, "x": 2}]}
                        }
                    },
                    {
                        "name": "alpha",
                        "type": "custom",
                        "description": "desc a",
                        "input_schema": {"required": ["b", "a"], "properties": {"z": {"type": "string"}, "a": {"type": "number"}}}
                    },
                    {
                        "type": "function",
                        "name": "beta",
                        "description": "desc b",
                        "parameters": {"properties": {"k2": {"enum": ["x", "y"]}, "k1": {"default": 1e5}}, "type": "object"}
                    },
                    {
                        "type": "function",
                        "name": "beta",
                        "description": "duplicate name different schema",
                        "parameters": {"type": "object", "properties": {"other": {"type": "boolean"}}}
                    }
                ],
                "messages": [
                    {"role": "system", "content": {"b": 2, "a": 1.500}},
                    {"role": "user", "content": [{"z": "hi\u0000\u001f", "a": 42}]},
                    {"role": "assistant", "content": "ok"},
                    {"role": "developer", "content": "dev"}
                ],
                "instructions": "   ",
                "input": [
                    {"role": "developer", "content": [{"b": 2, "a": 1}]},
                    {"role": "user", "content": "hello"},
                    {"type": "function_call", "call_id": "c1", "arguments": "{\"z\":1,\"a\":2}"}
                ]
            }"#,
        )
        .unwrap();

        let edge_bodies: Vec<Value> = vec![
            arb_body,
            json!({}),
            json!({"system": null, "tools": "not-an-array", "messages": "not-an-array"}),
            json!({"instructions": "non-empty instructions", "tools": [], "input": []}),
            json!({
                "tools": [
                    {"type": {"z": 1, "a": 2}, "name": {"y": 1, "x": 2}, "parameters": {"z": 1, "a": 2}}
                ],
                "messages": []
            }),
        ];

        for body in &edge_bodies {
            for kind in [
                ApiKind::Anthropic,
                ApiKind::OpenAiChat,
                ApiKind::OpenAiResponses,
            ] {
                for tools_desc in [false, true] {
                    let opts = DriftObserveOptions {
                        tools_description: tools_desc,
                    };
                    let actual = compute_structural_hash_with(body, kind, opts);
                    let expected = oracle_compute_structural_hash_with(body, kind, opts);
                    assert_eq!(
                        actual, expected,
                        "mismatch for kind={kind}, tools_desc={tools_desc}, body={body}"
                    );
                }
            }
        }
    }

    #[test]
    fn maybe_observe_uses_preconverted_cc_session_for_openai_bodies() {
        let headers = HeaderMap::new(); // 无 x-claude-code-session-id 头

        // OpenAI Chat 转换后形态（无 metadata）
        let chat_state = make_state();
        let chat_body1 = json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "system", "content": "sys-A"},
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi"}
            ],
            "tools": [{"type": "function", "function": {"name": "bash", "parameters": {"type": "object"}}}]
        });
        let chat_body2 = json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "system", "content": "sys-B"},
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi"}
            ],
            "tools": [{"type": "function", "function": {"name": "bash", "parameters": {"type": "object"}}}]
        });

        // 未传 cc_session 时回退到 anonymous（不稳定，跳过观测）
        assert!(
            maybe_observe_request_drift_with(
                true,
                &chat_state,
                &headers,
                &chat_body1,
                ApiKind::OpenAiChat,
                None,
                DriftObserveOptions::default(),
            )
            .is_none()
        );
        assert_eq!(chat_state.cache.lock().unwrap().0.len(), 0);
        assert_eq!(chat_state.cache.lock().unwrap().1.len(), 0);

        // 传入转换前 cc_session：播种 claude-code:sess-chat 并捕获后续 system 漂移
        assert!(
            maybe_observe_request_drift_with(
                true,
                &chat_state,
                &headers,
                &chat_body1,
                ApiKind::OpenAiChat,
                Some("sess-chat"),
                DriftObserveOptions::default(),
            )
            .is_none()
        );
        assert!(
            chat_state
                .cache
                .lock()
                .unwrap()
                .1
                .contains("claude-code:sess-chat")
        );

        let drift_parent = maybe_observe_request_drift_with(
            true,
            &chat_state,
            &headers,
            &chat_body2,
            ApiKind::OpenAiChat,
            Some("sess-chat"),
            DriftObserveOptions::default(),
        );
        assert_eq!(drift_parent.as_deref(), Some("claude-code:sess-chat"));

        // OpenAI Responses 转换后形态（无 metadata）
        let resp_state = make_state();
        let resp_body1 = json!({
            "model": "gpt-5",
            "instructions": "sys-A",
            "input": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi"}
            ],
            "tools": [{"type": "function", "name": "bash", "parameters": {"type": "object"}}]
        });
        let resp_body2 = json!({
            "model": "gpt-5",
            "instructions": "sys-B",
            "input": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi"}
            ],
            "tools": [{"type": "function", "name": "bash", "parameters": {"type": "object"}}]
        });

        assert!(
            maybe_observe_request_drift_with(
                true,
                &resp_state,
                &headers,
                &resp_body1,
                ApiKind::OpenAiResponses,
                Some("sess-resp"),
                DriftObserveOptions::default(),
            )
            .is_none()
        );
        let resp_parent = maybe_observe_request_drift_with(
            true,
            &resp_state,
            &headers,
            &resp_body2,
            ApiKind::OpenAiResponses,
            Some("sess-resp"),
            DriftObserveOptions::default(),
        );
        assert_eq!(resp_parent.as_deref(), Some("claude-code:sess-resp"));
    }

    #[test]
    fn conversation_drift_dims_exempts_only_natural_early_message_prefix_growth() {
        let h1 = compute_structural_hash(
            &anthropic_body("sys", json!([]), vec!["m0"]),
            ApiKind::Anthropic,
        );
        let h3 = compute_structural_hash(
            &anthropic_body("sys", json!([]), vec!["m0", "m1", "m2"]),
            ApiKind::Anthropic,
        );
        let h5 = compute_structural_hash(
            &anthropic_body("sys", json!([]), vec!["m0", "m1", "m2", "m3", "m4"]),
            ApiKind::Anthropic,
        );
        // 1 -> 3 -> 5 自然增长不报 drift
        assert!(conversation_drift_dims(&h1, &h3).is_empty());
        assert!(conversation_drift_dims(&h3, &h5).is_empty());

        // [m0, m1] -> [m0, X, m2] 既有条目变更仍报 early_messages，并保留首差异索引 1
        let h2 = compute_structural_hash(
            &anthropic_body("sys", json!([]), vec!["m0", "m1"]),
            ApiKind::Anthropic,
        );
        let h3_mut = compute_structural_hash(
            &anthropic_body("sys", json!([]), vec!["m0", "X", "m2"]),
            ApiKind::Anthropic,
        );
        assert_eq!(
            conversation_drift_dims(&h2, &h3_mut),
            vec!["early_messages"]
        );
        let diff = first_early_message_difference(&h2, &h3_mut).expect("diff");
        assert_eq!(diff.index, 1);

        // 收缩（5 -> 3）不豁免，仍报 early_messages
        assert_eq!(conversation_drift_dims(&h5, &h3), vec!["early_messages"]);

        // 增长同时伴随 system 变更：仅报 system，不误报 early_messages
        let h3_sys = compute_structural_hash(
            &anthropic_body("sys-B", json!([]), vec!["m0", "m1", "m2"]),
            ApiKind::Anthropic,
        );
        assert_eq!(conversation_drift_dims(&h1, &h3_sys), vec!["system"]);

        // 窗口满 8 条后再增第 9 条：early_messages 哈希不变，无 drift
        let h8 = compute_structural_hash(
            &anthropic_body(
                "sys",
                json!([]),
                vec!["m0", "m1", "m2", "m3", "m4", "m5", "m6", "m7"],
            ),
            ApiKind::Anthropic,
        );
        let h9 = compute_structural_hash(
            &anthropic_body(
                "sys",
                json!([]),
                vec!["m0", "m1", "m2", "m3", "m4", "m5", "m6", "m7", "m8"],
            ),
            ApiKind::Anthropic,
        );
        assert_eq!(h8.early_messages, h9.early_messages);
        assert!(conversation_drift_dims(&h8, &h9).is_empty());
    }
}
