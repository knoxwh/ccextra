// OpenAI chat/completions SSE → Anthropic messages SSE 状态机
//
// 采用"单 active block"模型(相比三独立 flag 更简洁):
// - 任意时刻只有一个 active block(text 或 thinking),切换类型时先 close 再开
// - tool 调用独立 pending map,不占 active block,完工时 flush 完整 input_json
// - 对齐 CPA ef99119e:tool 块开启未收尾期间到达的 text/thinking 进缓冲,
//   收尾后按独立块冲刷,保证 Anthropic 内容块严格顺序
// - 尾帧 usage-only / [DONE] / EOF 时统一 finalize(close 全部 + 刷缓冲 + message_delta + message_stop);
//   finish+usage 同帧只缓存 usage,不提前收尾;usage-only 帧仅在已收到 finish_reason 后才收尾,
//   中途 usage-only 只缓存(对齐 CPA trailing usage / b5978ab2)
//
// 核心难点:工具调用 index 一致。OpenAI 的 tool_calls[N] 用 index 标识,
// Anthropic 的 content_block 用连续 index 分配。两者需映射。

use std::collections::HashMap;

use async_stream::stream;
use bytes::{Bytes, BytesMut};
use futures::Stream;
use serde_json::Value;

use super::SseStreamPin;
use super::emit;
use super::parser::SseParser;
use ccextra_core::convert::fix_json_quotes;

/// active block 类型
#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockType {
    Text,
    Thinking,
}

/// 单条工具调用累积状态
struct ToolCall {
    id: String,
    name: String,
    arguments: String,
    block_index: i64,
    started: bool,
    start_emitted: bool,
    closed: bool,
}

/// OpenAI chat → Anthropic 状态机
struct ChatRelay {
    started: bool,
    finished: bool,
    model: String,
    id: String,
    finish_reason: String,

    // 单 active block
    active_block: Option<(BlockType, i64)>,
    next_block_index: i64,

    // 待发 tool calls(按 OpenAI index 索引)
    tool_calls: HashMap<usize, ToolCall>,
    // 对齐 CPA c449529e:上游省略 tool_calls[].index 时,chunk 内数组下标 → 实际累加器 key
    omitted_tool_call_indexes: HashMap<usize, usize>,
    saw_tool_call: bool,
    // 对齐 CPA ef99119e:当前开启未收尾的 tool 块(有 start 无 stop)
    open_tool_index: Option<usize>,
    // tool 块开启期间到达的 text/thinking,收尾后按独立块冲刷
    interleaved: Vec<(BlockType, String)>,

    // usage
    usage_seen: bool,
    usage_input: i64,
    usage_output: i64,
    usage_cached: i64,
    usage_cache_write: i64,
    // 已发射的 thinking 片段(去重)
    thinking_parts: Vec<String>,
    // 本回合是否发过 text(兜底判定用)
    has_text: bool,
    // 空 id 兜底合成计数(SanitizeClaudeToolID 同角色)
    synthetic_tool_ids: u64,
    // 入站 body 本地估算输入 token(http.rs 计算;上游流未回真实 usage 时占位)
    estimated_input: Option<usize>,
}

impl ChatRelay {
    fn new(estimated_input: Option<usize>) -> Self {
        Self {
            started: false,
            finished: false,
            model: String::new(),
            id: String::new(),
            finish_reason: String::new(),
            active_block: None,
            next_block_index: 0,
            tool_calls: HashMap::new(),
            omitted_tool_call_indexes: HashMap::new(),
            saw_tool_call: false,
            open_tool_index: None,
            interleaved: Vec::new(),
            usage_seen: false,
            usage_input: 0,
            usage_output: 0,
            usage_cached: 0,
            usage_cache_write: 0,
            thinking_parts: Vec::new(),
            has_text: false,
            synthetic_tool_ids: 0,
            estimated_input,
        }
    }

    /// 处理一个 SSE 事件,产出 anthropic 字节事件
    fn process(&mut self, ev: &super::parser::SseEvent) -> Vec<Bytes> {
        if self.finished {
            return Vec::new();
        }
        // [DONE] 标记
        if ev.data.trim() == "[DONE]" {
            return self.finish_done_marker();
        }

        let root: Value = match serde_json::from_str(&ev.data) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        if let Some(error) = root.get("error").filter(|error| error.is_object()) {
            let message = error
                .get("message")
                .and_then(|value| value.as_str())
                .or_else(|| root.get("message").and_then(|value| value.as_str()))
                .unwrap_or("upstream returned an error");
            return self.stream_error(message);
        }

        // 身份 + usage(任意 chunk 缓存)
        if !self.started
            && let Some(id) = root.get("id").and_then(|v| v.as_str())
            && !id.is_empty()
        {
            self.id = id.to_string();
        }
        if let Some(model) = root.get("model").and_then(|v| v.as_str())
            && !model.is_empty()
        {
            self.model = model.to_string();
        }
        // usage 双路径提取(对齐 Moonshot):优先顶层 usage,回退 choices[0].usage
        let mut has_usage = false;
        if let Some(usage) = root.get("usage").filter(|u| !u.is_null()) {
            self.cache_usage(usage);
            has_usage = true;
        } else if let Some(usage) = root.pointer("/choices/0/usage").filter(|u| !u.is_null()) {
            self.cache_usage(usage);
            has_usage = true;
        }

        // 对齐 CPA:finish+usage 同帧只缓存,权威 token(如 cached_tokens)常在
        // 尾帧 usage-only(无 choices[0])才到;此时或 [DONE]/EOF 再 finalize。
        let has_choice0 = root
            .get("choices")
            .and_then(|c| c.as_array())
            .and_then(|arr| arr.first())
            .is_some();
        if has_usage && !has_choice0 {
            if self.can_finalize_on_trailing_usage() {
                return self.finalize();
            }
            return Vec::new();
        }

        let Some(delta) = root.pointer("/choices/0/delta") else {
            return Vec::new();
        };

        let mut frames = self.ensure_started();

        // reasoning → thinking
        for text in collect_reasoning_texts(delta) {
            if self.thinking_distinct(&text) {
                frames.extend(self.emit_content_delta(BlockType::Thinking, &text));
            }
        }

        // content → text / typed parts 数组(对齐 CPA 6044c5d1)
        if let Some(content) = delta.get("content") {
            frames.extend(self.emit_delta_content(content));
        }

        // tool_calls (对齐 CPA 6c6473f8:忽略空数组,防止错误停止 reasoning)
        if let Some(tool_calls) = delta.get("tool_calls").and_then(|v| v.as_array())
            && !tool_calls.is_empty()
        {
            frames.extend(self.collect_tool_calls(tool_calls));
        }

        // finish_reason
        if let Some(fr) = root
            .pointer("/choices/0/finish_reason")
            .and_then(|v| v.as_str())
            && !fr.is_empty()
        {
            // 对齐 CPA 772c63c8 effectiveOpenAIFinishReason:
            // length/content_filter 优先于 tool 判定;累积 args 截断或
            // 非法 JSON 时降级 length(→max_tokens),不发非法 tool_use
            self.finish_reason = if fr == "length" || fr == "content_filter" {
                fr.to_string()
            } else if self.saw_tool_call && self.has_valid_tool_call_arguments() {
                "tool_calls".to_string()
            } else if self.saw_tool_call {
                "length".to_string()
            } else if fr == "tool_calls" {
                "stop".to_string()
            } else {
                fr.to_string()
            };
        }

        // finish+usage 同帧不 finalize(等尾帧 usage-only / [DONE] / EOF)

        frames
    }

    /// 尾帧 usage-only 可收尾的前置:必须已收到 finish_reason(对齐 CPA b5978ab2)。
    /// 中途 usage-only 帧只缓存 usage,否则会提前 finished 并丢弃后续内容。
    fn can_finalize_on_trailing_usage(&self) -> bool {
        !self.finish_reason.is_empty()
    }

    /// 缓存 usage 并做 cached 减法(与 extractOpenAIUsage 一致)
    fn cache_usage(&mut self, usage: &Value) {
        let (input, output, cached, cache_write) = super::extract_usage_chat(usage);
        self.usage_input = input;
        self.usage_output = output;
        self.usage_cached = cached;
        self.usage_cache_write = cache_write;
        self.usage_seen = true;
    }

    /// `[DONE]` 是 Chat 的显式终态;已开始消息即使缺 finish_reason 也按 end_turn 收尾。
    fn finish_done_marker(&mut self) -> Vec<Bytes> {
        if self.finished {
            return Vec::new();
        }
        if !self.started {
            return self.stream_error("upstream stream ended before response start");
        }
        self.finalize()
    }

    /// EOF 兜底:未见 Chat 终态时显式报 error,不把半个回答包装成正常完成。
    fn finish_eof(&mut self) -> Vec<Bytes> {
        if self.finished {
            return Vec::new();
        }
        if self.finish_reason.is_empty() {
            return self.stream_error("upstream stream ended before completion");
        }
        self.finalize()
    }

    /// 上游流中断/残缺 EOF:timeout_error(对齐 CPA Claude 408)。
    fn stream_error(&mut self, message: &str) -> Vec<Bytes> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        vec![emit::timeout_error_event(message)]
    }

    /// 统一收尾:close active + flush tool calls + message_delta + message_stop
    fn finalize(&mut self) -> Vec<Bytes> {
        if self.finished {
            return Vec::new();
        }
        let mut frames = self.ensure_started();
        self.close_active_block(&mut frames);
        // reasoning-only 空回合兜底:上游只回 reasoning、无 text 也无工具
        // (如 DeepSeek 推理回合),把 thinking 文本转成 text 块,避免 Claude
        // Code 收到零可见内容回合(对齐 sub2api chatMessageToAnthropicBlocks:
        // text=="" 且无 tool_calls 时 text=reasoning)。
        if !self.has_text && !self.saw_tool_call && !self.thinking_parts.is_empty() {
            let content = self.thinking_parts.join("");
            frames.extend(self.emit_content_delta(BlockType::Text, &content));
            self.close_active_block(&mut frames);
        }
        self.flush_pending_tool_calls(&mut frames);
        // 对齐 CPA ef99119e:工具块全部收尾后,刷缓冲的交错内容
        self.flush_interleaved(&mut frames);

        frames.push(emit::message_delta(
            // 对齐 CPA terminalOpenAIFinishReason:终态动态计算,无
            // finish_reason 的 [DONE] 回合仍按 saw_tool_call + args 校验兜底
            map_finish_reason(&self.effective_finish_reason()),
            None,
            self.usage_input,
            self.usage_output,
            self.usage_cached,
            self.usage_cache_write,
            -1, // chat 路径无 thinking_tokens
        ));
        frames.push(emit::message_stop());

        self.finished = true;
        frames
    }

    /// 确保 message_start 已发
    ///
    /// usage 填充策略:process 开头已解析过任意 chunk 的 usage(部分上游首
    /// chunk 即携带),有真实值用真实净值,cache 如实上报(全缓存回合净值
    /// 可为 0,由 cache_read 撑起 context);否则用入站 body 本地估算占位
    /// (占位兜底 1),让 cc context 过程中接近真实而非跳 1。流尾
    /// message_delta 以真实 usage 覆盖(上游全程沉默属残缺上游,delta 如实
    /// 报 0,不臆造)。cache 字段显式给出(0 或真实),不缺失,避免 Claude
    /// 把 undefined 当未知叠加。
    fn ensure_started(&mut self) -> Vec<Bytes> {
        if self.started {
            return Vec::new();
        }
        self.started = true;
        if self.usage_seen
            && (self.usage_input > 0 || self.usage_cached > 0 || self.usage_cache_write > 0)
        {
            // 真实 usage 已可用:input 为净值(已扣 cached),cache 如实上报。
            vec![emit::message_start(
                &self.id,
                &self.model,
                self.usage_input,
                self.usage_cached,
                false,
            )]
        } else {
            // 上游未回真实 usage(主流上游 usage 只在流尾):入站估算占位,
            // 量级接近真实;估算缺失时兜底 1。
            vec![emit::message_start(
                &self.id,
                &self.model,
                self.estimated_input.unwrap_or(1) as i64,
                0,
                true,
            )]
        }
    }

    /// 发 content_block_delta,自动开块(切换类型先 close 当前)
    fn emit_content_delta(&mut self, block_type: BlockType, content: &str) -> Vec<Bytes> {
        // 对齐 CPA ef99119e:tool 块开启未收尾时,交错 text/thinking 进缓冲,
        // 保持 Anthropic 内容块严格顺序
        if self.open_tool_index.is_some() {
            self.buffer_interleaved(block_type, content);
            return Vec::new();
        }
        // 发新内容前关掉待发 tool calls(它们不占 active block)
        let mut frames = self.close_pending_tool_calls();
        frames.extend(self.ensure_block(block_type));
        let Some((_, index)) = self.active_block else {
            return frames;
        };
        frames.push(match block_type {
            BlockType::Text => emit::content_block_delta_text(index, content),
            BlockType::Thinking => emit::content_block_delta_thinking(index, content),
        });
        frames
    }

    /// 确保 active block 与目标类型一致;不一致则 close 当前再开
    fn ensure_block(&mut self, block_type: BlockType) -> Vec<Bytes> {
        let mut frames = self.ensure_started();
        if let Some((active, _)) = self.active_block
            && active == block_type
        {
            return frames;
        }
        self.close_active_block(&mut frames);
        let index = self.next_block_index;
        self.next_block_index += 1;
        frames.push(match block_type {
            BlockType::Text => emit::content_block_start_text(index),
            BlockType::Thinking => emit::content_block_start_thinking(index),
        });
        self.active_block = Some((block_type, index));
        frames
    }

    /// close 当前 active block
    fn close_active_block(&mut self, frames: &mut Vec<Bytes>) {
        if let Some((_, index)) = self.active_block.take() {
            frames.push(emit::content_block_stop(index));
        }
    }

    /// 累积 tool_calls 增量
    fn collect_tool_calls(&mut self, tool_calls: &[Value]) -> Vec<Bytes> {
        let mut frames = Vec::new();
        for (array_index, tc) in tool_calls.iter().enumerate() {
            let incoming_id = tc
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());

            // 缺 index 用数组下标(对齐 CPA be1763e5);跨 chunk 新 id 时独立累加器
            // (对齐 CPA c449529e OmittedToolCallIndexes)。字段存在则走 Int(),非法值当 0。
            let index = if tc.get("index").is_none() {
                let pos = array_index;
                let mut index = self
                    .omitted_tool_call_indexes
                    .get(&pos)
                    .copied()
                    .unwrap_or(pos);
                let id_conflict = self.tool_calls.get(&index).is_some_and(|existing| {
                    incoming_id
                        .as_ref()
                        .is_some_and(|incoming| !existing.id.is_empty() && existing.id != *incoming)
                });
                if id_conflict {
                    let mut next_index = index + 1;
                    for &k in self.tool_calls.keys() {
                        if k >= next_index {
                            next_index = k + 1;
                        }
                    }
                    index = next_index;
                    self.omitted_tool_call_indexes.insert(pos, index);
                }
                index
            } else {
                tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize
            };
            {
                let call = self.tool_calls.entry(index).or_insert_with(|| ToolCall {
                    id: String::new(),
                    name: String::new(),
                    arguments: String::new(),
                    block_index: -1,
                    started: false,
                    start_emitted: false,
                    closed: false,
                });

                // 仅在 start 未发射时接受非空 string id(对齐 CPA c449529e)
                if let Some(ref id) = incoming_id
                    && !call.start_emitted
                {
                    call.id.clone_from(id);
                }

                if let Some(function) = tc.get("function") {
                    // name 同 id:仅在 start 未发射时接受非空值(对齐 CPA)
                    if let Some(name) = function.get("name").and_then(|v| v.as_str())
                        && !name.is_empty()
                        && !call.start_emitted
                    {
                        call.name = name.to_string();
                    }
                    if let Some(args) = function.get("arguments") {
                        match args {
                            Value::String(s) if !s.is_empty() => call.arguments.push_str(s),
                            Value::Object(_) | Value::Array(_) => {
                                call.arguments = args.to_string();
                            }
                            _ => {}
                        }
                    }
                }
            }

            // name+id 齐了 → 发 start
            let (started, ready) = match self.tool_calls.get(&index) {
                Some(c) => (c.started, !c.name.is_empty() && !c.id.is_empty()),
                None => continue,
            };
            if !started && ready {
                self.emit_tool_use_start(index, &mut frames);
            }
        }
        frames
    }

    /// 分配 tool_use 的 block index(帧在 flush 时发)
    fn emit_tool_use_start(&mut self, openai_index: usize, frames: &mut Vec<Bytes>) {
        let started = self.tool_calls.get(&openai_index).is_none_or(|c| c.started);
        if started {
            return;
        }
        // 工具调用开始前关闭 active text/thinking 块(对齐 emitToolUseStart),
        // 否则该块永远收不到 content_block_stop
        self.close_active_block(frames);
        let call = self.tool_calls.get_mut(&openai_index).unwrap();
        call.block_index = self.next_block_index;
        self.next_block_index += 1;
        call.started = true;
        self.saw_tool_call = true;
        self.open_tool_index = Some(openai_index);
    }

    /// 发一条 tool_use 的 content_block_start 帧(幂等)
    fn tool_use_start_frame(&mut self, openai_index: usize, frames: &mut Vec<Bytes>) {
        let call = self.tool_calls.get_mut(&openai_index).unwrap();
        if call.start_emitted {
            return;
        }
        if call.id.is_empty() {
            // 空 id 兜底(对齐 SanitizeClaudeToolID 合成 id),避免发非法块
            self.synthetic_tool_ids += 1;
            call.id = format!("toolu_ccextra_{}", self.synthetic_tool_ids);
        }
        let id = call.id.clone();
        let name = call.name.clone();
        let index = call.block_index;
        call.start_emitted = true;
        frames.push(emit::content_block_start_tool_use(index, &id, &name));
    }

    /// 终态 finish_reason(对齐 CPA effectiveOpenAIFinishReason):
    /// length/content_filter 原样保留;saw_tool_call 按 args 校验在
    /// tool_calls/length 间定;否则用已存值(空值由 map_finish_reason 兜底)
    fn effective_finish_reason(&self) -> String {
        resolve_finish_reason(
            &self.finish_reason,
            self.saw_tool_call,
            self.has_valid_tool_call_arguments(),
        )
    }

    /// 校验全部累积 tool arguments 可修复为合法 JSON object
    /// (对齐 CPA hasValidToolCallArguments:未开始的空占位项跳过,
    /// 空/"{}" 视为有效,其余经 fix_json_quotes 后必须解析成 object)
    fn has_valid_tool_call_arguments(&self) -> bool {
        for call in self.tool_calls.values() {
            if !call.start_emitted
                && call.name.is_empty()
                && call.id.is_empty()
                && call.arguments.is_empty()
            {
                continue;
            }
            if call.arguments.is_empty() {
                continue;
            }
            let args = call.arguments.trim();
            if args == "{}" {
                continue;
            }
            let fixed = fix_json_quotes(args);
            match serde_json::from_str::<Value>(&fixed) {
                Ok(v) if v.is_object() => {}
                _ => return false,
            }
        }
        true
    }

    /// 关闭所有待发 tool calls(发完整 input_json + stop)
    fn flush_pending_tool_calls(&mut self, frames: &mut Vec<Bytes>) {
        let mut indexes: Vec<usize> = self.tool_calls.keys().copied().collect();
        indexes.sort_unstable();
        for index in indexes {
            let (closed, started, name_empty) = match self.tool_calls.get(&index) {
                Some(c) => (c.closed, c.started, c.name.is_empty()),
                None => continue,
            };
            if closed {
                continue;
            }
            if !started {
                // 有 name 但没 id:兜底补分配
                if name_empty {
                    continue;
                }
                self.emit_tool_use_start(index, frames);
            }
            self.tool_use_start_frame(index, frames);
            let call = self.tool_calls.get(&index).unwrap();
            if !call.arguments.is_empty() {
                frames.push(emit::content_block_delta_input_json(
                    call.block_index,
                    &fix_json_quotes(&call.arguments),
                ));
            }
            frames.push(emit::content_block_stop(call.block_index));
            self.tool_calls.get_mut(&index).unwrap().closed = true;
        }
    }

    /// 缓冲交错内容(对齐 InterleavedContentChunks:同类型尾部合并)
    fn buffer_interleaved(&mut self, block_type: BlockType, text: &str) {
        if let Some((bt, buf)) = self.interleaved.last_mut()
            && *bt == block_type
        {
            buf.push_str(text);
            return;
        }
        self.interleaved.push((block_type, text.to_string()));
    }

    /// 刷缓冲交错内容(对齐 emitBufferedInterleavedContent):每段独立
    /// start→delta→stop,在全部工具块收尾后调用
    fn flush_interleaved(&mut self, frames: &mut Vec<Bytes>) {
        let chunks = std::mem::take(&mut self.interleaved);
        for (block_type, text) in chunks {
            if text.is_empty() {
                continue;
            }
            let index = self.next_block_index;
            self.next_block_index += 1;
            frames.push(match block_type {
                BlockType::Text => emit::content_block_start_text(index),
                BlockType::Thinking => emit::content_block_start_thinking(index),
            });
            frames.push(match block_type {
                BlockType::Text => emit::content_block_delta_text(index, &text),
                BlockType::Thinking => emit::content_block_delta_thinking(index, &text),
            });
            frames.push(emit::content_block_stop(index));
        }
    }

    /// 关闭待发 tool calls(发新 text/thinking 前调用)
    fn close_pending_tool_calls(&mut self) -> Vec<Bytes> {
        let mut frames = Vec::new();
        let mut indexes: Vec<usize> = self.tool_calls.keys().copied().collect();
        indexes.sort_unstable();
        for index in indexes {
            let (closed, started) = match self.tool_calls.get(&index) {
                Some(c) => (c.closed, c.started),
                None => continue,
            };
            if closed || !started {
                continue;
            }
            self.tool_use_start_frame(index, &mut frames);
            // 关闭前补发累积的 arguments(对齐 flush),否则工具 input 变空
            let (block_index, arguments) = {
                let call = self.tool_calls.get(&index).unwrap();
                (call.block_index, call.arguments.clone())
            };
            if !arguments.is_empty() {
                frames.push(emit::content_block_delta_input_json(
                    block_index,
                    &fix_json_quotes(&arguments),
                ));
            }
            frames.push(emit::content_block_stop(block_index));
            self.tool_calls.get_mut(&index).unwrap().closed = true;
            if self.open_tool_index == Some(index) {
                self.open_tool_index = None;
            }
        }
        frames
    }

    /// 处理 delta.content:字符串或 typed parts 数组
    /// (对齐 CPA 6044c5d1 convertOpenAIStreamingChunkToAnthropic content 分支)
    fn emit_delta_content(&mut self, content: &Value) -> Vec<Bytes> {
        match content {
            Value::String(text) if !text.is_empty() => {
                self.has_text = true;
                self.emit_content_delta(BlockType::Text, text)
            }
            Value::Array(parts) => {
                let mut frames = Vec::new();
                for part in parts {
                    match part {
                        Value::String(text) if !text.is_empty() => {
                            self.has_text = true;
                            frames.extend(self.emit_content_delta(BlockType::Text, text));
                        }
                        Value::Object(_) => match part.get("type").and_then(|v| v.as_str()) {
                            Some("thinking" | "reasoning") => {
                                let text = extract_content_part_thinking_text(part);
                                if !text.is_empty() && self.thinking_distinct(&text) {
                                    frames.extend(
                                        self.emit_content_delta(BlockType::Thinking, &text),
                                    );
                                }
                            }
                            Some("text") => {
                                let text = part.get("text").and_then(|v| v.as_str()).unwrap_or("");
                                if !text.is_empty() {
                                    self.has_text = true;
                                    frames.extend(self.emit_content_delta(BlockType::Text, text));
                                }
                            }
                            _ => {
                                // 未知 part 透传为 text JSON(对齐 CPA default → part.String())
                                let raw = part.to_string();
                                if !raw.is_empty() {
                                    self.has_text = true;
                                    frames.extend(self.emit_content_delta(BlockType::Text, &raw));
                                }
                            }
                        },
                        _ => {}
                    }
                }
                frames
            }
            _ => Vec::new(),
        }
    }

    /// thinking 去重:空白或重复片段跳过
    /// 对齐 appendReasoningTextIfDistinct:片段等于任一已发片段、
    /// 或等于全部已发拼接(累积快照式 provider)都丢弃
    fn thinking_distinct(&mut self, text: &str) -> bool {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return false;
        }
        let joined = self.thinking_parts.join("");
        if joined.trim() == trimmed {
            return false;
        }
        if self.thinking_parts.iter().any(|p| p.trim() == trimmed) {
            return false;
        }
        self.thinking_parts.push(text.to_string());
        true
    }
}

/// 从 content part 抽取 thinking 文本(对齐 CPA extractOpenAIContentPartThinkingText:
/// thinking / reasoning / reasoning_content / text,嵌套数组 join(""))
fn extract_content_part_thinking_text(part: &Value) -> String {
    for field in ["thinking", "reasoning", "reasoning_content", "text"] {
        if let Some(v) = part.get(field) {
            let mut texts = Vec::new();
            collect_reasoning_value(v, &mut texts);
            if !texts.is_empty() {
                return texts.join("");
            }
        }
    }
    String::new()
}

/// 从 delta 的多种字段提取 reasoning 文本
/// (对齐 collectOpenAIReasoningTexts:reasoning_content /
/// reasoning_details[] / reasoning / thinking 多种供应商拼写)
fn collect_reasoning_texts(delta: &Value) -> Vec<String> {
    let mut texts = Vec::new();
    if let Some(v) = delta.get("reasoning_content") {
        collect_reasoning_value(v, &mut texts);
    }
    if let Some(Value::Array(items)) = delta.get("reasoning_details") {
        for item in items {
            // 跳过仅加密项(同语义)
            if item.get("encrypted_content").is_some() || item.get("data").is_some() {
                continue;
            }
            for field in ["text", "reasoning", "thinking", "summary"] {
                if let Some(v) = item.get(field) {
                    collect_reasoning_value(v, &mut texts);
                    break;
                }
            }
        }
    }
    if let Some(v) = delta.get("reasoning") {
        collect_reasoning_value(v, &mut texts);
    }
    if let Some(v) = delta.get("thinking") {
        collect_reasoning_value(v, &mut texts);
    }
    texts
}

fn collect_reasoning_value(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::String(s) if !s.is_empty() => out.push(s.clone()),
        Value::Array(arr) => {
            for item in arr {
                collect_reasoning_value(item, out);
            }
        }
        Value::Object(obj) => {
            if let Some(Value::String(s)) = obj.get("text")
                && !s.is_empty()
            {
                out.push(s.clone());
            }
        }
        _ => {}
    }
}

/// OpenAI finish_reason → Anthropic stop_reason
pub(super) fn map_finish_reason(reason: &str) -> &'static str {
    match reason {
        "stop" => "end_turn",
        "length" => "max_tokens",
        "tool_calls" => "tool_use",
        "function_call" => "tool_use",
        "content_filter" => "refusal",
        _ => "end_turn",
    }
}

/// 终态 finish_reason 选择(对齐 CPA effectiveOpenAIFinishReason):
/// length/content_filter 原样保留;有工具调用时按 args 校验在
/// tool_calls/length 间定;否则用上游原值(空值由 map_finish_reason 兜底)。
/// 仅流式使用;非流式按 CPA c449529e 走 non_stream::map_nonstream_finish_reason。
pub(super) fn resolve_finish_reason(
    finish_reason: &str,
    saw_tool_call: bool,
    args_valid: bool,
) -> String {
    if finish_reason == "length" || finish_reason == "content_filter" {
        return finish_reason.to_string();
    }
    if saw_tool_call {
        return if args_valid {
            "tool_calls".to_string()
        } else {
            "length".to_string()
        };
    }
    finish_reason.to_string()
}

/// SSE 事件边界(空行 `\n\n` / `\r\n\r\n`)在 `buf` 中最后一次的结束位置(独占下标)。
/// 只找结束字节落在 `from..` 的分隔符;分隔符可起于 `from` 之前(跨 chunk)。
fn last_event_boundary(buf: &[u8], from: usize) -> Option<usize> {
    (from..buf.len()).rev().find_map(|j| {
        let end = j + 1;
        let head = &buf[..end];
        (buf[j] == b'\n' && (head.ends_with(b"\n\n") || head.ends_with(b"\r\n\r\n"))).then_some(end)
    })
}

/// 把新 chunk 并入未完结尾部,取出截至最后一个事件边界的完整事件字节。
/// 不变式:`pending` 内不含完整边界;字节内容与顺序不改。
fn take_complete_events(pending: &mut BytesMut, chunk: Bytes) -> Option<Bytes> {
    if pending.is_empty() {
        // 常见路径:chunk 恰好以边界结尾,零拷贝放行
        return match last_event_boundary(&chunk, 0) {
            Some(end) if end == chunk.len() => Some(chunk),
            Some(end) => {
                pending.extend_from_slice(&chunk[end..]);
                Some(chunk.slice(..end))
            }
            None => {
                pending.extend_from_slice(&chunk);
                None
            }
        };
    }
    let from = pending.len();
    pending.extend_from_slice(&chunk);
    let end = last_event_boundary(pending, from)?;
    Some(pending.split_to(end).freeze())
}

/// 直通终态跟踪:按解析出的完整 SSE 事件名(不按字节子串)记录
/// message_start、终态(message_stop / error)与是否见过非 ping 事件,正文里出现同名字样不算。
#[derive(Default)]
struct PassthroughTerminal {
    parser: SseParser,
    started: bool,
    terminal: bool,
    seen_event: bool,
}

impl PassthroughTerminal {
    fn observe(&mut self, bytes: &[u8]) {
        let events = self.parser.push(bytes);
        self.apply(events);
    }

    /// EOF:连同未完结尾部一起判断;无终态时,见过 message_start 或
    /// 零有效内容(空流、纯 ping 流)即为截断;其他非 Messages 事件流原样透传。
    fn truncated_at_eof(&mut self, tail: &[u8]) -> bool {
        let mut events = self.parser.push(tail);
        events.extend(self.parser.finish());
        self.apply(events);
        !self.terminal && (self.started || !self.seen_event)
    }

    fn apply(&mut self, events: Vec<super::parser::SseEvent>) {
        for event in events {
            if event.event.as_deref() != Some("ping") {
                self.seen_event = true;
            }
            match event.event.as_deref() {
                Some("message_start") => self.started = true,
                Some("message_stop" | "error") => self.terminal = true,
                _ => {}
            }
        }
    }
}

/// Claude 直通:字节级转发,只解析事件名以识别终态。
/// 只在完整事件边界放行(未完结尾部暂存),心跳/错误帧因此不会插进半截事件;
/// EOF 原样冲刷剩余字节,读失败/空闲超时丢弃半截事件再发 error。
/// 有意与 CPA 不同:干净 EOF 但见过 message_start 而无 message_stop/error 时,
/// 同样丢弃半截尾部并补 error,不让截断的回合看起来像正常结束。
pub fn relay_claude_passthrough<S>(stream: S) -> SseStreamPin
where
    S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    Box::pin(stream! {
        let mut stream = Box::pin(stream);
        let mut pending = BytesMut::new();
        let mut terminal = PassthroughTerminal::default();
        loop {
            match crate::sse::next_upstream_chunk(&mut stream).await {
                Ok(Some(Ok(chunk))) => {
                    if let Some(events) = take_complete_events(&mut pending, chunk) {
                        terminal.observe(&events);
                        yield Ok(events);
                    }
                }
                Ok(Some(Err(e))) => {
                    // 读失败发 timeout_error,避免下游只见 io::Error 断流
                    let cause = crate::sse::error_chain(&e);
                    yield Ok(crate::sse::emit::timeout_error_event(&format!("上游流中断: {cause}")));
                    return;
                }
                Ok(None) => {
                    let tail = pending.split().freeze();
                    if terminal.truncated_at_eof(&tail) {
                        tracing::warn!("Claude 直通上游流在 message_stop 前结束");
                        yield Ok(crate::sse::emit::timeout_error_event(
                            "upstream stream ended before message_stop",
                        ));
                        return;
                    }
                    if !tail.is_empty() {
                        yield Ok(tail);
                    }
                    return;
                }
                Err(msg) => {
                    yield Ok(crate::sse::emit::timeout_error_event(msg));
                    return;
                }
            }
        }
    })
}

/// OpenAI chat → Anthropic SSE 状态机(realtime)
pub fn relay_openai_chat_to_anthropic<S>(
    stream: S,
    estimated_input_tokens: Option<usize>,
) -> SseStreamPin
where
    S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    let mut stream = Box::pin(stream);
    let mut parser = SseParser::new();
    let mut relay = ChatRelay::new(estimated_input_tokens);

    Box::pin(stream! {
        loop {
            let chunk = match crate::sse::next_upstream_chunk(&mut stream).await {
                Ok(Some(Ok(c))) => c,
                Ok(Some(Err(e))) => {
                    for out in relay.stream_error(&e.to_string()) {
                        yield Ok(out);
                    }
                    return;
                }
                Ok(None) => break,
                Err(msg) => {
                    for out in relay.stream_error(msg) {
                        yield Ok(out);
                    }
                    return;
                }
            };
            for ev in parser.push(&chunk) {
                for out in relay.process(&ev) {
                    yield Ok(out);
                }
            }
            // 终态事件已完整下发后不再等上游 EOF(对齐 sub2api 277aa1411:
            // finished 后事件本就被忽略,提前结束无语义差异)
            if relay.finished {
                break;
            }
        }
        // 流结束 flush
        for ev in parser.finish() {
            for out in relay.process(&ev) {
                yield Ok(out);
            }
        }
        // EOF 兜底:未见终态的残缺流由状态机转 error。
        for out in relay.finish_eof() {
            yield Ok(out);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sse_ev(data: impl Into<String>) -> super::super::parser::SseEvent {
        super::super::parser::SseEvent {
            event: Some("chat.completion.chunk".into()),
            data: data.into(),
        }
    }

    fn done_ev() -> super::super::parser::SseEvent {
        super::super::parser::SseEvent {
            event: None,
            data: "[DONE]".into(),
        }
    }

    /// finish(+usage) 后跟 [DONE] 收尾(对齐生产流;同帧不提前 finalize)
    fn process_then_done(r: &mut ChatRelay, data: &str) -> Vec<Bytes> {
        let mut out = r.process(&sse_ev(data));
        out.extend(r.process(&done_ev()));
        out
    }

    /// 从 SSE 文本抽出 tool_use start / input_json_delta / stop 计数
    fn collect_tool_use_events(s: &str) -> (Vec<Value>, Vec<Value>, usize) {
        let mut starts = Vec::new();
        let mut deltas = Vec::new();
        let mut stops = 0;
        for block in s.split("event: ") {
            if block.starts_with("content_block_start") {
                if let Some(data) = block.split_once("data: ").map(|(_, rest)| rest) {
                    let json = data.split("\n\n").next().unwrap_or(data).trim();
                    if let Ok(v) = serde_json::from_str::<Value>(json)
                        && v["content_block"]["type"] == "tool_use"
                    {
                        starts.push(v);
                    }
                }
            } else if block.starts_with("content_block_delta") {
                if let Some(data) = block.split_once("data: ").map(|(_, rest)| rest) {
                    let json = data.split("\n\n").next().unwrap_or(data).trim();
                    if let Ok(v) = serde_json::from_str::<Value>(json)
                        && v["delta"]["type"] == "input_json_delta"
                    {
                        deltas.push(v);
                    }
                }
            } else if block.starts_with("content_block_stop") {
                stops += 1;
            }
        }
        (starts, deltas, stops)
    }

    #[test]
    fn test_sse_format() {
        let b = emit::sse("message_start", &json!({"type": "message_start"}));
        assert_eq!(
            b,
            Bytes::from("event: message_start\ndata: {\"type\":\"message_start\"}\n\n")
        );
    }

    #[test]
    fn test_message_start_uses_estimated_when_usage_silent() {
        // 上游未回真实 usage 时,message_start 用入站估算占位(context 不跳 1)
        let mut r = ChatRelay::new(Some(567));
        let out = r.process(&super::super::parser::SseEvent {
            event: Some("chat.completion.chunk".into()),
            data: r#"{"id":"1","choices":[{"delta":{"content":"hi"}}]}"#.into(),
        });
        let start = out
            .iter()
            .find(|b| b.starts_with(b"event: message_start"))
            .expect("message_start 应存在");
        let s = String::from_utf8_lossy(start);
        let v: Value = serde_json::from_str(s.split_once("data: ").unwrap().1.trim()).unwrap();
        assert_eq!(v["message"]["usage"]["input_tokens"], 567);
        assert_eq!(v["message"]["usage"]["cache_read_input_tokens"], 0);
    }

    #[test]
    fn test_message_start_prefers_real_usage_when_present() {
        // 上游首 chunk 即带真实 usage 时,message_start 用真实净值 + cache,
        // 不用估算占位(占位可能偏离上游 tokenizer)。
        let mut r = ChatRelay::new(Some(99999));
        let out = r.process(&super::super::parser::SseEvent {
            event: Some("chat.completion.chunk".into()),
            data: r#"{"id":"1","choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":100,"completion_tokens":20,
                "prompt_tokens_details":{"cached_tokens":70}}}"#
                .into(),
        });
        let start = out
            .iter()
            .find(|b| b.starts_with(b"event: message_start"))
            .expect("message_start 应存在");
        let s = String::from_utf8_lossy(start);
        let v: Value = serde_json::from_str(s.split_once("data: ").unwrap().1.trim()).unwrap();
        let usage = &v["message"]["usage"];
        // 真实净值 = prompt - cached = 30,不用占位
        assert_eq!(usage["input_tokens"], 30);
        assert_eq!(usage["cache_read_input_tokens"], 70);
        assert_eq!(usage["cache_creation_input_tokens"], 0);
    }

    #[test]
    fn test_message_start_all_cached_uses_real_net_and_read() {
        // 全缓存回合:净值 0 但 cache_read 有值,仍走真实分支(cache 撑起 context)
        let mut r = ChatRelay::new(None);
        let out = r.process(&super::super::parser::SseEvent {
            event: Some("chat.completion.chunk".into()),
            data: r#"{"id":"1","choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":70,"completion_tokens":20,
                "prompt_tokens_details":{"cached_tokens":70}}}"#
                .into(),
        });
        let start = out
            .iter()
            .find(|b| b.starts_with(b"event: message_start"))
            .expect("message_start 应存在");
        let s = String::from_utf8_lossy(start);
        let v: Value = serde_json::from_str(s.split_once("data: ").unwrap().1.trim()).unwrap();
        let usage = &v["message"]["usage"];
        assert_eq!(usage["input_tokens"], 0);
        assert_eq!(usage["cache_read_input_tokens"], 70);
    }

    #[test]
    fn test_text_stream() {
        let mut r = ChatRelay::new(None);
        let ev1 = super::super::parser::SseEvent {
            event: Some("chat.completion.chunk".into()),
            data: r#"{"id":"1","choices":[{"delta":{"content":"hi "}}]}"#.into(),
        };
        let out1 = r.process(&ev1);
        // 首 chunk 应发 message_start + content_block_start + content_block_delta
        assert!(out1.iter().any(|b| b.starts_with(b"event: message_start")));
        assert!(
            out1.iter()
                .any(|b| b.starts_with(b"event: content_block_start"))
        );
        assert!(
            out1.iter()
                .any(|b| b.starts_with(b"event: content_block_delta"))
        );

        let out2 = process_then_done(
            &mut r,
            r#"{"id":"1","choices":[{"delta":{"content":"there"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        );
        // [DONE] 后应发 content_block_stop + message_delta + message_stop
        assert!(
            out2.iter()
                .any(|b| b.starts_with(b"event: content_block_stop"))
        );
        assert!(out2.iter().any(|b| b.starts_with(b"event: message_delta")));
        assert!(out2.iter().any(|b| b.starts_with(b"event: message_stop")));
    }

    #[test]
    fn test_interleaved_text_while_tool_open_buffers_until_close() {
        // 对齐 CPA ef99119e:tool 块开启未收尾时到达的 text 不得插出交错块;
        // 缓冲在工具收尾后按独立 start→delta→stop 冲刷
        let mut r = ChatRelay::new(None);
        // tool_calls 完整到达(start 帧延迟到收尾,但块进入开启态)
        let out1 = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"get_weather","arguments":""}}]}}]}"#.into(),
        });
        assert!(
            out1.iter()
                .all(|b| !b.starts_with(b"event: content_block_start"))
        );
        // tool 开启期间到达 text → 必须缓冲,不发 delta/stop
        let out2 = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"choices":[{"delta":{"content":"hi"}}]}"#.into(),
        });
        assert!(out2.is_empty(), "开启期间 text 应缓冲: {out2:?}");
        // args 后续增量仍须累积,不得因提前收尾而丢失
        let _ = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"city\":\"SF\"}"}}]}}]}"#.into(),
        });
        // finalize:tool 块收尾后刷缓冲 text,再收尾消息
        let out3 = process_then_done(
            &mut r,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        );
        let buf3 = out3.concat();
        let s = String::from_utf8_lossy(&buf3);
        assert!(s.contains("tool_use"), "应先收尾 tool 块: {s}");
        assert!(s.contains("text_delta"), "缓冲 text 应冲刷: {s}");
        assert!(s.contains("SF"), "args 不得丢失: {s}");
        // 顺序:tool_use 的 input_json(缓冲 text 之前)不得被 text 顶开
        let tool_input = s.find("input_json_delta").unwrap();
        let text_delta = s.find("text_delta").unwrap();
        assert!(tool_input < text_delta, "tool 块应先于缓冲 text 收尾: {s}");
    }

    #[test]
    fn test_tool_call_stream() {
        let mut r = ChatRelay::new(None);
        // chunk1: tool_calls 第一个片段,id+name(ai 模型下仅累积,finish 才 flush 发 start)
        let out1 = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"get_weather","arguments":""}}]}}]}"#.into(),
        });
        // 会发 message_start,但工具 start 帧延迟到 finish 才发
        assert!(out1.iter().any(|b| b.starts_with(b"event: message_start")));
        assert!(
            !out1
                .iter()
                .any(|b| b.starts_with(b"event: content_block_start"))
        );

        // chunk2: arguments 增量(累积,不在流中逐段发)
        let out2 = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"city\":"}}]}}]}"#.into(),
        });
        assert!(out2.is_empty());

        // chunk3: finish_reason + usage → 关闭块 + 发完整 input_json_delta
        let out3 = process_then_done(
            &mut r,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        );
        assert!(
            out3.iter()
                .any(|b| b.starts_with(b"event: content_block_stop"))
        );
        assert!(
            out3.iter()
                .any(|b| b.starts_with(b"event: content_block_delta"))
        );
        assert!(out3.iter().any(|b| b.starts_with(b"event: message_delta")));
    }

    #[test]
    fn test_omitted_tool_call_index_preserves_parallel_calls() {
        // 对齐 CPA be1763e5:同 chunk 并行 tool_calls 缺 index 时按数组下标累积
        let mut r = ChatRelay::new(None);
        let out = process_then_done(
            &mut r,
            r#"{"id":"c1","model":"m","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"id":"call_weather","type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"Paris\"}"}},{"id":"call_time","type":"function","function":{"name":"get_time","arguments":"{\"tz\":\"UTC\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        );
        let buf = out.concat();
        let s = String::from_utf8_lossy(&buf);
        let mut starts = Vec::new();
        let mut deltas = Vec::new();
        let mut stops = 0;
        for block in s.split("event: ") {
            if block.starts_with("content_block_start") {
                if let Some(data) = block.split_once("data: ").map(|(_, rest)| rest) {
                    let json = data.split("\n\n").next().unwrap_or(data).trim();
                    if let Ok(v) = serde_json::from_str::<Value>(json)
                        && v["content_block"]["type"] == "tool_use"
                    {
                        starts.push(v);
                    }
                }
            } else if block.starts_with("content_block_delta") {
                if let Some(data) = block.split_once("data: ").map(|(_, rest)| rest) {
                    let json = data.split("\n\n").next().unwrap_or(data).trim();
                    if let Ok(v) = serde_json::from_str::<Value>(json)
                        && v["delta"]["type"] == "input_json_delta"
                    {
                        deltas.push(v);
                    }
                }
            } else if block.starts_with("content_block_stop") {
                stops += 1;
            }
        }
        assert_eq!(starts.len(), 2, "应有两个 tool_use start,实际: {s}");
        assert_eq!(starts[0]["content_block"]["id"], "call_weather");
        assert_eq!(starts[0]["content_block"]["name"], "get_weather");
        assert_eq!(starts[1]["content_block"]["id"], "call_time");
        assert_eq!(starts[1]["content_block"]["name"], "get_time");
        assert_eq!(deltas.len(), 2, "应有两个 input_json_delta,实际: {s}");
        let first: Value =
            serde_json::from_str(deltas[0]["delta"]["partial_json"].as_str().unwrap()).unwrap();
        let second: Value =
            serde_json::from_str(deltas[1]["delta"]["partial_json"].as_str().unwrap()).unwrap();
        assert_eq!(first["city"], "Paris");
        assert_eq!(second["tz"], "UTC");
        assert_eq!(stops, 2, "应有两个 content_block_stop,实际: {s}");
        assert!(s.contains("\"stop_reason\":\"tool_use\""), "实际: {s}");
    }

    #[test]
    fn test_omitted_tool_call_index_separate_chunks_preserves_parallel_calls() {
        // 对齐 CPA c449529e:跨 chunk 省略 index、各带新 id 时应开两个累加器
        let mut r = ChatRelay::new(None);
        r.process(&sse_ev(
            r#"{"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"id":"call_paris","type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"Paris\"}"}}]}}]}"#,
        ));
        r.process(&sse_ev(
            r#"{"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"id":"call_tokyo","type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"Tokyo\"}"}}]}}]}"#,
        ));
        let out = process_then_done(
            &mut r,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        );
        let buf = out.concat();
        let s = String::from_utf8_lossy(&buf);
        let (starts, deltas, stops) = collect_tool_use_events(&s);
        assert_eq!(starts.len(), 2, "应有两个 tool_use start,实际: {s}");
        assert_eq!(starts[0]["content_block"]["id"], "call_paris");
        assert_eq!(starts[0]["content_block"]["name"], "get_weather");
        assert_eq!(starts[1]["content_block"]["id"], "call_tokyo");
        assert_eq!(starts[1]["content_block"]["name"], "get_weather");
        assert_eq!(deltas.len(), 2, "应有两个 input_json_delta,实际: {s}");
        let first: Value =
            serde_json::from_str(deltas[0]["delta"]["partial_json"].as_str().unwrap()).unwrap();
        let second: Value =
            serde_json::from_str(deltas[1]["delta"]["partial_json"].as_str().unwrap()).unwrap();
        assert_eq!(first["city"], "Paris");
        assert_eq!(second["city"], "Tokyo");
        assert_eq!(stops, 2, "应有两个 content_block_stop,实际: {s}");
        assert!(s.contains("\"stop_reason\":\"tool_use\""), "实际: {s}");
    }

    #[test]
    fn test_omitted_tool_call_index_separate_chunks_with_fragmented_args() {
        // 对齐 CPA c449529e:缺 index 跨 chunk + 参数分片,映射位应续写同一累加器
        let mut r = ChatRelay::new(None);
        r.process(&sse_ev(
            r#"{"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"id":"call_paris","type":"function","function":{"name":"get_weather","arguments":"{\"city\":"}}]}}]}"#,
        ));
        r.process(&sse_ev(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"function":{"arguments":"\"Paris\"}"}}]}}]}"#,
        ));
        r.process(&sse_ev(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"id":"call_tokyo","type":"function","function":{"name":"get_weather","arguments":"{\"city\":"}}]}}]}"#,
        ));
        r.process(&sse_ev(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"function":{"arguments":"\"Tokyo\"}"}}]}}]}"#,
        ));
        let out = process_then_done(
            &mut r,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        );
        let buf = out.concat();
        let s = String::from_utf8_lossy(&buf);
        let (starts, deltas, _stops) = collect_tool_use_events(&s);
        assert_eq!(starts.len(), 2, "应有两个 tool_use start,实际: {s}");
        assert_eq!(starts[0]["content_block"]["id"], "call_paris");
        assert_eq!(starts[1]["content_block"]["id"], "call_tokyo");
        assert_eq!(deltas.len(), 2, "应有两个 input_json_delta,实际: {s}");
        let first: Value =
            serde_json::from_str(deltas[0]["delta"]["partial_json"].as_str().unwrap()).unwrap();
        let second: Value =
            serde_json::from_str(deltas[1]["delta"]["partial_json"].as_str().unwrap()).unwrap();
        assert_eq!(first["city"], "Paris");
        assert_eq!(second["city"], "Tokyo");
        assert!(s.contains("\"stop_reason\":\"tool_use\""), "实际: {s}");
    }

    #[test]
    fn test_with_index_tool_calls_unchanged_parallel() {
        // 显式 index 路径不受 OmittedToolCallIndexes 影响
        let mut r = ChatRelay::new(None);
        r.process(&sse_ev(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"fa","arguments":"{\"x\":1}"}}]}}]}"#,
        ));
        r.process(&sse_ev(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_b","function":{"name":"fb","arguments":"{\"y\":2}"}}]}}]}"#,
        ));
        let out = process_then_done(
            &mut r,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
        );
        let buf = out.concat();
        let s = String::from_utf8_lossy(&buf);
        let (starts, deltas, stops) = collect_tool_use_events(&s);
        assert_eq!(starts.len(), 2, "{s}");
        assert_eq!(starts[0]["content_block"]["id"], "call_a");
        assert_eq!(starts[1]["content_block"]["id"], "call_b");
        assert_eq!(deltas.len(), 2, "{s}");
        assert_eq!(stops, 2, "{s}");
    }

    #[test]
    fn test_tool_call_single_quote_arguments_fixed() {
        // 上游增量输出单引号参数(非标准 JSON),flush 时应修复为双引号
        let mut r = ChatRelay::new(None);
        r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"get_weather","arguments":""}}]}}]}"#.into(),
        });
        r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{'city': 'beij"}}]}}]}"#.into(),
        });
        r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"ing'}"}}]}}]}"#.into(),
        });
        let out = process_then_done(
            &mut r,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        );
        let joined = out
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect::<Vec<_>>()
            .join("");
        assert!(
            joined.contains(r#"\"city\": \"beijing\""#),
            "单引号参数应被修复,实际: {joined}"
        );
        assert!(!joined.contains('\''), "修复后不应残留单引号");
    }

    #[test]
    fn test_reasoning_deduplication() {
        let mut r = ChatRelay::new(None);
        // 第一次发 reasoning
        let out1 = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"id":"1","choices":[{"delta":{"reasoning_content":"thinking A"}}]}"#.into(),
        });
        assert!(
            out1.iter()
                .any(|b| String::from_utf8_lossy(b).contains("thinking A"))
        );

        // 重复发同样的 reasoning(去重)
        let out2 = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"choices":[{"delta":{"reasoning_content":"thinking A"}}]}"#.into(),
        });
        assert!(out2.is_empty());

        // 新 reasoning 应发出
        let out3 = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"choices":[{"delta":{"reasoning_content":"thinking B"}}]}"#.into(),
        });
        assert!(
            out3.iter()
                .any(|b| String::from_utf8_lossy(b).contains("thinking B"))
        );
    }

    #[test]
    fn test_reasoning_only_fallback_text() {
        // 上游只回 reasoning(如 DeepSeek 推理回合):finalize 时 thinking 转 text
        let mut r = ChatRelay::new(None);
        r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"id":"1","choices":[{"delta":{"reasoning_content":"think step 1"}}]}"#.into(),
        });
        r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"choices":[{"delta":{"reasoning_content":" think step 2"}}]}"#.into(),
        });
        let out = process_then_done(
            &mut r,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        );
        let buf = out.concat();
        let s = String::from_utf8_lossy(&buf);
        // 兜底 text 块输出拼接后的 thinking 内容
        assert!(s.contains("think step 1 think step 2"), "实际: {s}");
        let text_deltas = s.matches("text_delta").count();
        assert!(text_deltas >= 1, "应有 text_delta,实际: {s}");
        assert!(s.contains("message_stop"), "实际: {s}");
    }

    #[test]
    fn test_reasoning_only_fallback_skipped_with_text() {
        // 有 text 的正常回合:不触发兜底,text 只发一次
        let mut r = ChatRelay::new(None);
        let out1 = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"id":"1","choices":[{"delta":{"reasoning_content":"think"}}]}"#.into(),
        });
        let buf1 = out1.concat();
        let s1 = String::from_utf8_lossy(&buf1);
        assert!(
            s1.contains("thinking_delta"),
            "thinking 应正常发出,实际: {s1}"
        );
        let out = process_then_done(
            &mut r,
            r#"{"choices":[{"delta":{"content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        );
        let buf = out.concat();
        let s = String::from_utf8_lossy(&buf);
        assert!(s.contains("answer"), "实际: {s}");
        assert!(
            s.matches("text_delta").count() <= 1,
            "有 text 时不得重复输出兜底,实际: {s}"
        );
    }

    #[test]
    fn test_reasoning_only_fallback_skipped_with_tool() {
        // reasoning + 工具调用回合:不得兜底成 text(工具回合无可见文本正常)
        let mut r = ChatRelay::new(None);
        r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"id":"1","choices":[{"delta":{"reasoning_content":"think"}}]}"#.into(),
        });
        r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"get_weather","arguments":"{}"}}]}}]}"#.into(),
        });
        let out = process_then_done(
            &mut r,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        );
        let buf = out.concat();
        let s = String::from_utf8_lossy(&buf);
        assert!(!s.contains("text_delta"), "工具回合不得兜底 text,实际: {s}");
        assert!(s.contains("tool_use"), "应有 tool_use 块,实际: {s}");
    }

    #[test]
    fn test_done_marker_without_message_errors() {
        // 空流仅收到 [DONE]:没有有效消息可收尾,显式报 error。
        let mut r = ChatRelay::new(None);
        let out = r.process(&super::super::parser::SseEvent {
            event: None,
            data: "[DONE]".into(),
        });
        let buf = out.concat();
        let s = String::from_utf8_lossy(&buf);
        assert!(s.contains("event: error"), "残缺 DONE 应发 error,实际: {s}");
        assert!(
            !s.contains("message_start"),
            "残缺流不得伪造 message_start,实际: {s}"
        );
        assert!(
            !s.contains("message_stop"),
            "残缺流不得发 message_stop,实际: {s}"
        );
    }

    #[test]
    fn test_done_marker_after_content_without_finish_reason_finalizes() {
        let mut r = ChatRelay::new(None);
        r.process(&super::super::parser::SseEvent {
            event: None,
            data: r#"{"id":"1","model":"m","choices":[{"delta":{"content":"hi"}}]}"#.into(),
        });
        let out = r.process(&super::super::parser::SseEvent {
            event: None,
            data: "[DONE]".into(),
        });
        let buf = out.concat();
        let s = String::from_utf8_lossy(&buf);
        assert!(
            s.contains("event: message_delta"),
            "[DONE] 应完成消息,实际: {s}"
        );
        assert!(
            s.contains("event: message_stop"),
            "[DONE] 应停止消息,实际: {s}"
        );
        assert!(!s.contains("event: error"), "[DONE] 不应转 error,实际: {s}");
    }

    #[test]
    fn test_eof_after_content_without_terminal_errors() {
        let mut r = ChatRelay::new(None);
        r.process(&super::super::parser::SseEvent {
            event: None,
            data: r#"{"id":"1","model":"m","choices":[{"delta":{"content":"partial"}}]}"#.into(),
        });
        let out = r.finish_eof();
        let buf = out.concat();
        let s = String::from_utf8_lossy(&buf);
        assert!(s.contains("event: error"), "残缺 EOF 应发 error,实际: {s}");
        assert!(
            s.contains("\"type\":\"timeout_error\""),
            "残缺 EOF 应为 timeout_error,实际: {s}"
        );
        assert!(
            !s.contains("message_delta"),
            "残缺 EOF 不得发正常 message_delta,实际: {s}"
        );
        assert!(
            !s.contains("message_stop"),
            "残缺 EOF 不得发正常 message_stop,实际: {s}"
        );
    }

    #[test]
    fn test_error_terminal_ignores_followup_chunk() {
        let mut r = ChatRelay::new(None);
        r.process(&super::super::parser::SseEvent {
            event: None,
            data: "[DONE]".into(),
        });
        let out = r.process(&super::super::parser::SseEvent {
            event: None,
            data: r#"{"id":"1","model":"m","choices":[{"delta":{"content":"late"}}]}"#.into(),
        });
        assert!(out.is_empty(), "error 后续 chunk 应忽略,实际: {out:?}");
    }

    #[test]
    fn test_top_level_error_is_forwarded() {
        let mut r = ChatRelay::new(None);
        let out = r.process(&super::super::parser::SseEvent {
            event: None,
            data: r#"{"error":{"message":"upstream overloaded"}}"#.into(),
        });
        let buf = out.concat();
        let s = String::from_utf8_lossy(&buf);
        assert!(
            s.starts_with("event: error"),
            "顶层 error 应立即转发,实际: {s}"
        );
        assert!(
            s.contains("upstream overloaded"),
            "应保留上游错误消息,实际: {s}"
        );
    }

    #[test]
    fn test_done_marker_after_finish_reason_stops() {
        // finish+usage 同帧不收尾;[DONE] 才 finalize
        let mut r = ChatRelay::new(None);
        let out1 = r.process(&sse_ev(
            r#"{"id":"1","model":"m","usage":{"prompt_tokens":1,"completion_tokens":1},
                "choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
        ));
        assert!(
            !out1.iter().any(|b| b.starts_with(b"event: message_stop")),
            "同帧不得提前 message_stop,实际: {out1:?}"
        );
        let out2 = r.process(&done_ev());
        assert!(
            out2.iter().any(|b| b.starts_with(b"event: message_delta")),
            "[DONE] 应收尾,实际: {out2:?}"
        );
        assert!(
            out2.iter().any(|b| b.starts_with(b"event: message_stop")),
            "[DONE] 应 message_stop,实际: {out2:?}"
        );
        let out3 = r.process(&done_ev());
        assert!(out3.is_empty(), "重复 [DONE] 应幂等为空,实际: {out3:?}");
    }

    #[test]
    fn test_trailing_usage_only_applies_cached_tokens() {
        // 对齐 CPA:finish 同帧初步 usage 无 cached;尾帧 usage-only 带权威 cached_tokens
        let mut r = ChatRelay::new(None);
        let out1 = r.process(&sse_ev(
            r#"{"id":"c1","model":"m","choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":140025,"completion_tokens":741,"prompt_tokens_details":{}}}"#,
        ));
        assert!(
            !out1.iter().any(|b| b.starts_with(b"event: message_delta")),
            "同帧不得提前 message_delta"
        );
        let out2 = r.process(&sse_ev(
            r#"{"id":"c1","model":"m","choices":[],"usage":{"prompt_tokens":140025,"completion_tokens":741,
                "prompt_tokens_details":{"cached_tokens":139136}}}"#,
        ));
        let buf = out2.concat();
        let s = String::from_utf8_lossy(&buf);
        assert!(
            s.contains("event: message_delta"),
            "尾帧应 finalize,实际: {s}"
        );
        let delta = out2
            .iter()
            .find(|b| b.starts_with(b"event: message_delta"))
            .unwrap();
        let payload = String::from_utf8_lossy(delta);
        let v: Value =
            serde_json::from_str(payload.split_once("data: ").unwrap().1.trim()).unwrap();
        assert_eq!(v["usage"]["cache_read_input_tokens"], 139136);
        assert_eq!(v["usage"]["input_tokens"], 889); // 140025 - 139136
        assert_eq!(v["usage"]["output_tokens"], 741);
        assert!(out2.iter().any(|b| b.starts_with(b"event: message_stop")));
    }

    #[test]
    fn test_mid_stream_usage_only_does_not_finalize() {
        // 对齐 CPA b5978ab2:finish_reason 之前的 usage-only 帧只缓存,不收尾、不丢后续内容
        let mut r = ChatRelay::new(None);
        r.process(&sse_ev(
            r#"{"id":"c1","model":"m","choices":[{"delta":{"role":"assistant","content":"hello"},"finish_reason":null}]}"#,
        ));
        let mid = r.process(&sse_ev(
            r#"{"id":"c1","model":"m","choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        ));
        assert!(mid.is_empty(), "中途 usage-only 不得产出事件: {mid:?}");
        let mut all = r
            .process(&sse_ev(
                r#"{"id":"c1","model":"m","choices":[{"delta":{"content":" world"},"finish_reason":"stop"}]}"#,
            ))
            .concat();
        all.extend(r.process(&done_ev()).concat());
        let s = String::from_utf8_lossy(&all);
        assert!(s.contains("world"), "后续内容不得被丢弃: {s}");
        assert_eq!(s.matches("event: message_delta").count(), 1);
        assert_eq!(s.matches("event: message_stop").count(), 1);
        assert!(
            s.find("world").unwrap() < s.find("event: message_stop").unwrap(),
            "message_stop 不得早于剩余文本: {s}"
        );
    }

    #[test]
    fn test_mid_stream_usage_only_then_eof_without_finish_errors() {
        // 对齐 CPA b5978ab2 EOF 用例:中途 usage-only 后无 finish_reason/[DONE] 截断 → error,不 message_stop
        let mut r = ChatRelay::new(None);
        r.process(&sse_ev(
            r#"{"id":"c1","model":"m","choices":[{"delta":{"role":"assistant","content":"partial"},"finish_reason":null}]}"#,
        ));
        r.process(&sse_ev(
            r#"{"id":"c1","model":"m","choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        ));
        let out = r.finish_eof().concat();
        let s = String::from_utf8_lossy(&out);
        assert!(s.contains("event: error"), "应报 error: {s}");
        assert!(!s.contains("event: message_stop"), "不得 message_stop: {s}");
    }

    #[test]
    fn test_finish_reason_mapping() {
        assert_eq!(map_finish_reason("stop"), "end_turn");
        assert_eq!(map_finish_reason("length"), "max_tokens");
        assert_eq!(map_finish_reason("tool_calls"), "tool_use");
        assert_eq!(map_finish_reason("function_call"), "tool_use");
        assert_eq!(map_finish_reason("unknown"), "end_turn");
    }

    #[test]
    fn test_tool_truncated_args_finish_maps_max_tokens() {
        // 对齐 CPA 772c63c8:args 截断(非法 JSON)时 finish 降级 length,
        // 不发 tool_use,客户端拿不到非法 tool input
        let mut r = ChatRelay::new(None);
        let _ = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"id":"1","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"write_file","arguments":"{\"path\":\"/tmp/t.txt\",\"content\":\"hello"}}]}}]}"#.into(),
        });
        let out2 = process_then_done(
            &mut r,
            r#"{"id":"1","choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":400}}"#,
        );
        let bufs = out2.concat();
        let s = String::from_utf8_lossy(&bufs);
        assert!(s.contains("\"stop_reason\":\"max_tokens\""), "{s}");
    }

    #[test]
    fn test_tool_valid_args_finish_maps_tool_use() {
        // 合法 args 不受影响:stop/tool_calls 仍映射 tool_use
        let mut r = ChatRelay::new(None);
        let _ = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"id":"1","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"write_file","arguments":"{\"path\":\"/tmp/t.txt\"}"}}]}}]}"#.into(),
        });
        let out = process_then_done(
            &mut r,
            r#"{"id":"1","choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":20}}"#,
        );
        let bufs = out.concat();
        let s = String::from_utf8_lossy(&bufs);
        assert!(s.contains("\"stop_reason\":\"tool_use\""), "{s}");
    }

    #[test]
    fn test_length_and_content_filter_priority_over_tool() {
        // 对齐 CPA 772c63c8:length/content_filter 优先于 saw_tool_call
        let mut r = ChatRelay::new(None);
        let _ = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"id":"1","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"f","arguments":"{}"}}]}}]}"#.into(),
        });
        let out = process_then_done(
            &mut r,
            r#"{"id":"1","choices":[{"delta":{},"finish_reason":"length"}],"usage":{"prompt_tokens":10,"completion_tokens":400}}"#,
        );
        let bufs = out.concat();
        let s = String::from_utf8_lossy(&bufs);
        assert!(s.contains("\"stop_reason\":\"max_tokens\""), "{s}");

        let mut r = ChatRelay::new(None);
        let _ = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"id":"1","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"f","arguments":"{}"}}]}}]}"#.into(),
        });
        let out = process_then_done(
            &mut r,
            r#"{"id":"1","choices":[{"delta":{},"finish_reason":"content_filter"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        );
        let bufs = out.concat();
        let s = String::from_utf8_lossy(&bufs);
        assert!(s.contains("\"stop_reason\":\"refusal\""), "{s}");
    }

    #[test]
    fn test_tool_whitespace_args_finish_maps_max_tokens() {
        // 纯空白 args 非法(对齐 CPA:TrimSpace 后为空 → 无效)
        let mut r = ChatRelay::new(None);
        let _ = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"id":"1","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"f","arguments":" \n\t"}}]}}]}"#.into(),
        });
        let out = process_then_done(
            &mut r,
            r#"{"id":"1","choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":2}}"#,
        );
        let bufs = out.concat();
        let s = String::from_utf8_lossy(&bufs);
        assert!(s.contains("\"stop_reason\":\"max_tokens\""), "{s}");
    }

    #[test]
    fn test_tool_empty_args_finish_maps_tool_use() {
        // 空 arguments(无参调用)有效:仍映射 tool_use(对齐 CPA
        // TestStreamingTool_EmptyArgumentsWithToolCallsEmitsToolUse)
        let mut r = ChatRelay::new(None);
        let _ = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"id":"1","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"f"}}]}}]}"#.into(),
        });
        let out = process_then_done(
            &mut r,
            r#"{"id":"1","choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":2}}"#,
        );
        let bufs = out.concat();
        let s = String::from_utf8_lossy(&bufs);
        assert!(s.contains("\"stop_reason\":\"tool_use\""), "{s}");
    }

    #[test]
    fn test_tool_parallel_one_truncated_maps_max_tokens() {
        // 并行 tool_calls 任一项截断即整体降级(对齐 CPA
        // TestStreamingTool_ParallelCallsOneTruncatedEmitsMaxTokens)
        let mut r = ChatRelay::new(None);
        let _ = r.process(&sse_ev(
            r#"{"id":"1","choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"call_1","function":{"name":"f","arguments":"{}"}},
                {"index":1,"id":"call_2","function":{"name":"g","arguments":"{\"a\":"}}
            ]}}]}"#,
        ));
        let out = process_then_done(
            &mut r,
            r#"{"id":"1","choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":2}}"#,
        );
        let bufs = out.concat();
        let s = String::from_utf8_lossy(&bufs);
        assert!(s.contains("\"stop_reason\":\"max_tokens\""), "{s}");
    }

    #[test]
    fn test_done_without_finish_reason_truncated_args_maps_max_tokens() {
        // 无 finish_reason 的 [DONE] 终态动态计算(对齐 CPA
        // TestStreamingTool_TruncatedArgumentsWithoutFinishReasonEmitsMaxTokens)
        let mut r = ChatRelay::new(None);
        let _ = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"id":"1","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"write_file","arguments":"{\"path\":\"/tmp/t.txt\",\"content\":\"hello"}}]}}]}"#.into(),
        });
        let out = r.process(&super::super::parser::SseEvent {
            event: None,
            data: "[DONE]".into(),
        });
        let bufs = out.concat();
        let s = String::from_utf8_lossy(&bufs);
        assert!(s.contains("\"stop_reason\":\"max_tokens\""), "{s}");
    }

    #[test]
    fn test_tool_name_ignored_after_start_emitted() {
        // 对齐 CPA:start 已发射后,后续 chunk 的不同 name/id 不改写累加器
        let mut r = ChatRelay::new(None);
        let _ = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"id":"1","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"write_file","arguments":""}}]}}]}"#.into(),
        });
        // 本地 content_block_start 延迟到关块/flush 才发,这里直接置位模拟已发射
        assert!(r.tool_calls[&0].started);
        r.tool_calls.get_mut(&0).unwrap().start_emitted = true;
        let _ = r.process(&super::super::parser::SseEvent {
            event: Some("c".into()),
            data: r#"{"id":"1","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"other","arguments":"{}"}}]}}]}"#.into(),
        });
        assert_eq!(r.tool_calls[&0].name, "write_file");
        assert_eq!(r.tool_calls[&0].id, "call_1");
    }

    #[tokio::test]
    async fn test_claude_passthrough_read_error_emits_error_event() {
        use futures::StreamExt;
        let stream = futures::stream::iter(vec![
            Ok(Bytes::from(
                "event: message_start\ndata: {\"type\":\"message_start\"}\n\n",
            )),
            Err(std::io::Error::other("upstream read failed")),
        ]);
        let out: Vec<_> = relay_claude_passthrough(stream).collect().await;
        assert_eq!(out.len(), 2, "应先转发字节再发 error: {out:?}");
        assert!(out[0].is_ok());
        let err_frame = out[1].as_ref().expect("读失败应变 Ok(error_event)");
        let s = String::from_utf8_lossy(err_frame);
        assert!(s.contains("event: error"), "实际: {s}");
        assert!(s.contains("上游流中断"), "实际: {s}");
        assert!(
            s.contains("\"type\":\"timeout_error\""),
            "读失败应为 timeout_error,实际: {s}"
        );
    }

    fn passthrough_chunks(chunks: &[&'static str]) -> Vec<Result<Bytes, std::io::Error>> {
        chunks
            .iter()
            .map(|c| Ok(Bytes::from_static(c.as_bytes())))
            .collect()
    }

    async fn collect_passthrough(items: Vec<Result<Bytes, std::io::Error>>) -> Vec<Bytes> {
        use futures::StreamExt;
        relay_claude_passthrough(futures::stream::iter(items))
            .map(|r| r.unwrap())
            .collect()
            .await
    }

    #[tokio::test]
    async fn test_claude_passthrough_releases_only_complete_events_byte_exact() {
        // 边界跨 chunk(`\n` | `\n`)、CRLF 边界跨 chunk、单 chunk 多事件 + 半截尾部
        let chunks = [
            "event: a\ndata: {\"x\":",
            "1}\n",
            "\nevent: b\r\ndata: 2\r\n\r",
            "\nevent: c\ndata: 3\n\nevent: d\nda",
            "ta: 4\n\n",
        ];
        let out = collect_passthrough(passthrough_chunks(&chunks)).await;
        let frames: Vec<String> = out
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect();
        assert_eq!(
            frames,
            vec![
                "event: a\ndata: {\"x\":1}\n\n",
                // CRLF 边界 `\r` | `\n` 跨 chunk;同批完整事件合并放行
                "event: b\r\ndata: 2\r\n\r\nevent: c\ndata: 3\n\n",
                "event: d\ndata: 4\n\n",
            ]
        );
        assert_eq!(frames.concat(), chunks.concat(), "字节必须逐字一致");
    }

    #[tokio::test]
    async fn test_claude_passthrough_flushes_unterminated_tail_on_eof() {
        let chunks = ["event: a\ndata: 1\n\n", "data: tail-without-boundary"];
        let out = collect_passthrough(passthrough_chunks(&chunks)).await;
        assert_eq!(out.len(), 2);
        assert_eq!(out.concat(), chunks.concat().into_bytes());
    }

    #[tokio::test]
    async fn test_claude_passthrough_error_drops_partial_event() {
        let mut items = passthrough_chunks(&["event: a\ndata: 1\n\nevent: b\ndata: {\"half"]);
        items.push(Err(std::io::Error::other("upstream read failed")));
        let out = collect_passthrough(items).await;
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(&out[0][..], b"event: a\ndata: 1\n\n");
        let err = String::from_utf8_lossy(&out[1]);
        assert!(
            err.starts_with("event: error\n"),
            "错误帧须起于事件边界: {err}"
        );
        assert!(!err.contains("half"), "半截事件不得拼入: {err}");
    }

    const START: &str = "event: message_start\ndata: {\"type\":\"message_start\"}\n\n";

    #[tokio::test]
    async fn test_claude_passthrough_eof_without_message_stop_emits_error() {
        // 正文含 message_stop 字样、半截尾部:都不算终态;尾部丢弃,error 起于事件边界
        let chunks = [
            START,
            "event: content_block_delta\ndata: {\"text\":\"event: message_stop\"}\n\n",
            "event: content_block_delta\ndata: {\"half",
        ];
        let out = collect_passthrough(passthrough_chunks(&chunks)).await;
        assert_eq!(out.len(), 3, "{out:?}");
        assert_eq!(out[..2].concat(), chunks[..2].concat().into_bytes());
        let err = String::from_utf8_lossy(&out[2]);
        assert!(err.starts_with("event: error\n"), "{err}");
        assert!(err.contains("\"type\":\"timeout_error\""), "{err}");
        assert!(
            err.contains("upstream stream ended before message_stop"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn test_claude_passthrough_empty_stream_emits_error() {
        // 空流:零字节
        let out = collect_passthrough(passthrough_chunks(&[])).await;
        assert_eq!(out.len(), 1, "{out:?}");
        let err = String::from_utf8_lossy(&out[0]);
        assert!(err.starts_with("event: error\n"), "{err}");
        assert!(err.contains("\"type\":\"timeout_error\""), "{err}");
        assert!(
            err.contains("upstream stream ended before message_stop"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn test_claude_passthrough_ping_only_emits_error() {
        // 只有 ping 无 message_start
        let out = collect_passthrough(passthrough_chunks(&[
            "event: ping\ndata: {\"type\":\"ping\"}\n\n",
            "event: ping\ndata: {\"type\":\"ping\"}\n\n",
        ]))
        .await;
        assert_eq!(out.len(), 3, "{out:?}");
        assert_eq!(&out[0][..], b"event: ping\ndata: {\"type\":\"ping\"}\n\n");
        assert_eq!(&out[1][..], b"event: ping\ndata: {\"type\":\"ping\"}\n\n");
        let err = String::from_utf8_lossy(&out[2]);
        assert!(err.starts_with("event: error\n"), "{err}");
        assert!(err.contains("\"type\":\"timeout_error\""), "{err}");
    }

    #[tokio::test]
    async fn test_claude_passthrough_terminal_events_add_nothing() {
        let cases: [&[&'static str]; 3] = [
            // message_stop 事件名跨 chunk 切分
            &[
                START,
                "event: message_",
                "stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ],
            // 上游自己发了 error:不重复补
            &[START, "event: error\ndata: {\"type\":\"error\"}\n\n"],
            // message_stop 在未以空行结尾的尾部:照旧原样冲刷
            &[
                START,
                "event: message_stop\ndata: {\"type\":\"message_stop\"}",
            ],
        ];
        for chunks in cases {
            let out = collect_passthrough(passthrough_chunks(chunks)).await;
            assert_eq!(out.concat(), chunks.concat().into_bytes(), "{chunks:?}");
        }
    }

    #[tokio::test]
    async fn test_claude_passthrough_read_error_includes_source_chain() {
        #[derive(Debug)]
        struct Body(std::io::Error);
        impl std::fmt::Display for Body {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("error reading a body from connection")
            }
        }
        impl std::error::Error for Body {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let root = std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "unexpected EOF during chunk size line",
        );
        let mut items = passthrough_chunks(&[START]);
        items.push(Err(std::io::Error::other(Body(root))));
        let out = collect_passthrough(items).await;
        let err = String::from_utf8_lossy(&out[1]);
        assert!(
            err.contains(
                "上游流中断: error reading a body from connection: unexpected EOF during chunk size line"
            ),
            "{err}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_claude_passthrough_keepalive_never_splits_event() {
        use futures::StreamExt;
        // 半截事件后静默 25s(> 10s 心跳间隔):心跳只能落在事件边界
        let upstream = stream! {
            yield Ok::<_, std::io::Error>(Bytes::from_static(b"event: a\ndata: 1\n\nevent: b\nda"));
            tokio::time::sleep(std::time::Duration::from_secs(25)).await;
            yield Ok(Bytes::from_static(b"ta: 2\n\n"));
        };
        let out: Vec<Bytes> = crate::sse::relay(
            ccextra_core::route::Protocol::Claude,
            upstream,
            None,
            None,
            None,
            None,
            None,
        )
        .map(|r| r.unwrap())
        .collect()
        .await;
        let keepalive: &[u8] = b": keepalive\n\n";
        assert!(
            out.iter().any(|f| &f[..] == keepalive),
            "静默期应有心跳: {out:?}"
        );
        let business: Vec<u8> = out
            .iter()
            .filter(|f| &f[..] != keepalive)
            .flat_map(|f| f.to_vec())
            .collect();
        assert_eq!(
            business,
            b"event: a\ndata: 1\n\nevent: b\ndata: 2\n\n".to_vec()
        );
        assert!(
            out.iter()
                .filter(|f| &f[..] != keepalive)
                .all(|f| f.ends_with(b"\n\n"))
        );
    }

    #[test]
    fn test_delta_content_typed_parts_nested_thinking_and_text() {
        // 对齐 CPA TestStreaming_DeltaContentTypedPartsArrayEmitsThinkingAndTextBlocks
        let mut r = ChatRelay::new(None);
        let out1 = r.process(&sse_ev(
            r#"{"choices":[{"index":0,"delta":{"content":[{"type":"thinking","thinking":[{"type":"text","text":"The"}],"closed":true}]},"finish_reason":null}]}"#,
        ));
        let out2 = r.process(&sse_ev(
            r#"{"choices":[{"index":0,"delta":{"content":[{"type":"thinking","thinking":[{"type":"text","text":" done."}],"closed":true},{"type":"text","text":"hello"}]},"finish_reason":null}]}"#,
        ));
        let out3 = process_then_done(
            &mut r,
            r#"{"choices":[{"index":0,"delta":{"content":""},"finish_reason":"stop"}],"usage":{"prompt_tokens":19,"completion_tokens":38}}"#,
        );
        let buf = [out1, out2, out3].concat().concat();
        let s = String::from_utf8_lossy(&buf);

        let mut block_starts = Vec::new();
        let mut thinking_deltas = Vec::new();
        let mut text_deltas = Vec::new();
        for block in s.split("event: ") {
            if block.starts_with("content_block_start") {
                if let Some(data) = block.split_once("data: ").map(|(_, rest)| rest) {
                    let json = data.split("\n\n").next().unwrap_or(data).trim();
                    if let Ok(v) = serde_json::from_str::<Value>(json)
                        && let Some(t) = v["content_block"]["type"].as_str()
                    {
                        block_starts.push(t.to_string());
                    }
                }
            } else if block.starts_with("content_block_delta")
                && let Some(data) = block.split_once("data: ").map(|(_, rest)| rest)
            {
                let json = data.split("\n\n").next().unwrap_or(data).trim();
                if let Ok(v) = serde_json::from_str::<Value>(json) {
                    match v["delta"]["type"].as_str() {
                        Some("thinking_delta") => thinking_deltas
                            .push(v["delta"]["thinking"].as_str().unwrap_or("").to_string()),
                        Some("text_delta") => {
                            text_deltas.push(v["delta"]["text"].as_str().unwrap_or("").to_string())
                        }
                        _ => {}
                    }
                }
            }
        }
        assert_eq!(
            block_starts,
            ["thinking", "text"],
            "实际 starts={block_starts:?} s={s}"
        );
        assert_eq!(
            thinking_deltas,
            ["The", " done."],
            "实际 thinking={thinking_deltas:?}"
        );
        assert_eq!(text_deltas, ["hello"], "实际 text={text_deltas:?}");
    }

    #[test]
    fn test_delta_content_typed_parts_plain_and_unknown_passthrough() {
        // 对齐 CPA TestStreaming_DeltaContentTypedPartsArrayPlainThinkingAndUnknownPassthrough
        let mut r = ChatRelay::new(None);
        r.process(&sse_ev(
            r#"{"choices":[{"index":0,"delta":{"content":[]},"finish_reason":null}]}"#,
        ));
        let out = r.process(&sse_ev(
            r#"{"choices":[{"index":0,"delta":{"content":[{"type":"thinking","thinking":"step 1"},{"type":"reasoning","text":" step 2"},{"type":"text","text":"answer: "},{"type":"custom_part","payload":"raw"}]},"finish_reason":null}]}"#,
        ));
        let fin = process_then_done(
            &mut r,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
        );
        let buf = [out, fin].concat().concat();
        let s = String::from_utf8_lossy(&buf);

        let mut thinking_deltas = Vec::new();
        let mut text_deltas = Vec::new();
        for block in s.split("event: ") {
            if block.starts_with("content_block_delta")
                && let Some(data) = block.split_once("data: ").map(|(_, rest)| rest)
            {
                let json = data.split("\n\n").next().unwrap_or(data).trim();
                if let Ok(v) = serde_json::from_str::<Value>(json) {
                    match v["delta"]["type"].as_str() {
                        Some("thinking_delta") => thinking_deltas
                            .push(v["delta"]["thinking"].as_str().unwrap_or("").to_string()),
                        Some("text_delta") => {
                            text_deltas.push(v["delta"]["text"].as_str().unwrap_or("").to_string())
                        }
                        _ => {}
                    }
                }
            }
        }
        assert_eq!(
            thinking_deltas.join(""),
            "step 1 step 2",
            "thinking={thinking_deltas:?}"
        );
        assert_eq!(text_deltas.len(), 2, "text={text_deltas:?} s={s}");
        assert_eq!(text_deltas[0], "answer: ");
        assert!(
            text_deltas[1].contains("custom_part") && text_deltas[1].contains("raw"),
            "unknown 应透传 JSON,实际: {}",
            text_deltas[1]
        );
    }
}
