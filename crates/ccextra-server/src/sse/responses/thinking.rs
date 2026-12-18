use bytes::Bytes;
use serde_json::Value;

use crate::sse::emit;
use ccextra_core::convert::CODEX_COMMENTARY_SIGNATURE_MARKER;

use super::state_machine::ResponsesRelay;

impl ResponsesRelay {
    pub(crate) fn start_thinking(&mut self) -> Vec<Bytes> {
        if self.thinking_open {
            return Vec::new();
        }
        let mut out = self.ensure_started();
        self.thinking_index = self.next_block_index;
        self.next_block_index += 1;
        self.thinking_open = true;
        out.push(emit::content_block_start_thinking(self.thinking_index));
        out
    }

    pub(crate) fn thinking_delta(&self, text: &str) -> Vec<Bytes> {
        if text.is_empty() || !self.thinking_open {
            return Vec::new();
        }
        vec![emit::content_block_delta_thinking(
            self.thinking_index,
            text,
        )]
    }

    /// reasoning delta 统一进块:先收 text,再开 thinking 块发内容
    /// (reasoning_summary_text.delta 与明文 reasoning_text.delta 共用)
    pub(crate) fn plaintext_reasoning_delta(&mut self, root: &Value) -> Vec<Bytes> {
        let delta = root.get("delta").and_then(|v| v.as_str()).unwrap_or("");
        let mut out = self.stop_text();
        out.extend(self.finalize_commentary_block());
        self.commentary_message_open = false;
        out.extend(self.start_thinking());
        out.extend(self.thinking_delta(delta));
        self.thinking_summary_seen = true;
        out
    }

    /// 关闭 thinking 块:有 signature 先发 signature_delta(加密内容回放闭环)
    /// 对齐 CPA `finalizeCodexCommentaryBlock`:关 commentary thinking,
    /// 发内部 marker 作 signature,不吞掉后续 reasoning 的 pending signature。
    pub(crate) fn finalize_commentary_block(&mut self) -> Vec<Bytes> {
        if !self.commentary_message_open || !self.thinking_open {
            return Vec::new();
        }
        self.finalize_thinking()
    }

    pub(crate) fn finalize_thinking(&mut self) -> Vec<Bytes> {
        if !self.thinking_open {
            return Vec::new();
        }
        let mut out = Vec::new();
        // 对齐 CPA 531721bf:commentary 块发内部 marker,保留真实 reasoning signature
        if self.commentary_message_open {
            out.push(emit::content_block_delta_signature(
                self.thinking_index,
                CODEX_COMMENTARY_SIGNATURE_MARKER,
            ));
        } else if !self.thinking_signature.is_empty() {
            out.push(emit::content_block_delta_signature(
                self.thinking_index,
                &self.thinking_signature,
            ));
        }
        out.push(emit::content_block_stop(self.thinking_index));
        self.thinking_open = false;
        out
    }

    /// 无 summary 只有 encrypted_content 的 reasoning item:开块即收尾
    pub(crate) fn finalize_signature_only_thinking(&mut self) -> Vec<Bytes> {
        if self.thinking_signature.is_empty() {
            return Vec::new();
        }
        let mut out = self.start_thinking();
        out.extend(self.finalize_thinking());
        out
    }
}
