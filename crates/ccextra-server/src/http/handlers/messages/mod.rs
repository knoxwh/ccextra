use axum::{body::Body, extract::State, http::HeaderMap, response::Response};

use crate::http::AppState;
use crate::http::auth::check_secret;
use crate::http::error::AppError;

mod deliver;
mod diagnostics;
mod execute;
mod outbound;
mod prepare;
mod relay;

pub(crate) use deliver::deliver_response;
pub(crate) use execute::execute_upstream_request;
pub(crate) use prepare::{PreparedMessageRequest, prepare_message_request};
// 保持拆分前 handlers::messages::* 的对外路径(含仅 http/tests.rs 使用的项)
#[allow(unused_imports)]
pub(crate) use diagnostics::{inbound_headers_json, upstream_log_stem};
#[allow(unused_imports)]
pub(crate) use execute::ExecutedUpstream;
#[allow(unused_imports)]
pub(crate) use outbound::{
    apply_payload_overrides, resolve_outbound_model, should_inject_prompt_cache_key,
};
#[allow(unused_imports)]
pub(crate) use prepare::{OAuthRefreshTarget, ReplayScope};

#[cfg(test)]
use deliver::build_upstream_error_response;
#[cfg(test)]
use relay::{initial_sse_error_message, is_initial_sse_error, next_business_frame};

pub async fn handle_messages(
    State(state): State<AppState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, AppError> {
    let started = std::time::Instant::now();
    let mut fields: Option<crate::http::access_log::AccessFields> = None;
    let result = async {
        // 同读锁捕获快照与 unfit 世代,与 /reload 写锁内 clear 成对:
        // prepare 中途 await 期间 reload 增代后,旧快照请求的 mark 必被丢弃。
        let (effective_snapshot, unfit_generation) = state.snapshot_and_unfit_generation().await;
        check_secret(&headers, &effective_snapshot.runtime.secret).await?;
        let bytes = crate::limits::read_inbound_body(body).await?;

        let mut prepared = prepare_message_request(
            &state,
            &headers,
            &bytes,
            &effective_snapshot,
            uri.query(),
            unfit_generation,
        )
        .await?;
        // 入站原文已在 prepare 内解析完毕，立即释放，避免在等待上游与流式转发期间常驻内存。
        drop(bytes);
        fields = Some(crate::http::access_log::AccessFields::from_prepared(
            &prepared,
        ));

        let executed = execute_upstream_request(
            &mut prepared,
            &effective_snapshot.runtime.upstream,
            &effective_snapshot.runtime.user_agents,
        )
        .await?;

        deliver_response(
            &state,
            &mut prepared,
            executed,
            &effective_snapshot.runtime.upstream,
            &effective_snapshot.runtime.user_agents,
        )
        .await
    }
    .await;
    match result {
        Ok(resp) => Ok(crate::http::access_log::finish(resp, fields, started)),
        Err(e) => {
            crate::http::access_log::log_error(fields.as_ref(), e.status.as_u16(), started);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use ccextra_core::route::Protocol;
    use serde_json::{Value, json};
    use std::sync::Arc;

    use crate::sse::SseStreamPin;
    use futures::stream;

    fn frame(s: &str) -> Result<Bytes, std::io::Error> {
        Ok(Bytes::from(s.to_string()))
    }

    fn pinned(frames: Vec<Result<Bytes, std::io::Error>>) -> SseStreamPin {
        Box::pin(stream::iter(frames))
    }

    async fn error_response_json(body: &[u8]) -> Value {
        let resp =
            build_upstream_error_response(axum::http::StatusCode::BAD_REQUEST, body, false, None)
                .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// 上游输入 token 超限错误消息在当前协议下原样透传,不加 Google 专用前缀
    #[tokio::test]
    async fn google_token_exceeded_message_is_not_prefixed() {
        let msg = "The input token count (1050377) exceeds the maximum number of tokens allowed (1048576).";
        let body = serde_json::to_vec(
            &json!({"error": {"code": 400, "message": msg, "status": "INVALID_ARGUMENT"}}),
        )
        .unwrap();
        let v = error_response_json(&body).await;
        assert_eq!(v["error"]["message"], msg);
    }

    /// 多个心跳后到达 error 帧:心跳全部跳过,仍被首帧错误检测识别,message 可提取。
    #[tokio::test]
    async fn next_business_frame_returns_error_frame_after_keepalive() {
        let mut out = pinned(vec![
            frame(": keepalive\n\n"),
            frame(": keepalive\n\n"),
            frame(
                "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"boom\"}}\n\n",
            ),
        ]);
        let first = next_business_frame(&mut out).await.unwrap().unwrap();
        assert!(is_initial_sse_error(&first));
        assert_eq!(initial_sse_error_message(&first), "boom");
    }

    /// 只有心跳后 EOF:返回 None(触发重试/502 路径),不把心跳当首帧。
    #[tokio::test]
    async fn next_business_frame_keepalive_then_eof_is_none() {
        let mut out = pinned(vec![frame(": keepalive\n\n")]);
        assert!(next_business_frame(&mut out).await.is_none());
    }

    /// error 帧 data 非法 JSON 时回退原始文本,不 panic。
    #[test]
    fn initial_sse_error_message_falls_back_to_raw_text() {
        let f = Bytes::from("event: error\ndata: not-json\n\n");
        assert!(is_initial_sse_error(&f));
        assert_eq!(
            initial_sse_error_message(&f),
            "event: error\ndata: not-json"
        );
    }

    fn stub_prepared_without_account_id() -> PreparedMessageRequest {
        let body_json = json!({"model": "gpt-test", "input": []});
        PreparedMessageRequest {
            route: ccextra_core::route::RouteDecision {
                provider: "codex".into(),
                provider_index: 0,
                protocol: Protocol::OpenAiResponses,
                upstream_model: "gpt-test".into(),
                matched_model: "gpt-test".into(),
            },
            body_json,
            encoded_body: Bytes::new(),
            is_stream: false,
            upstream_is_stream: false,
            upstream_base_urls: vec!["https://example.invalid".into()],
            active_base_url: None,
            upstream_key: "tok".into(),
            upstream_proxy: None,
            oauth_refresh: None,
            session_id: None,
            thread_id: None,
            extra_headers: HeaderMap::new(),
            inbound_user_agent: None,
            inbound_query: None,
            estimated_input_tokens: None,
            tool_names: None,
            replay: ReplayScope::None,
            inbound_model: Arc::from("gpt-test"),
            token_scope: None,
            drift_usage_scope: None,
            unfit_generation: 0,
        }
    }

    /// 访问日志只含路由元数据:上游 key、header、body 内容均不得出现。
    #[test]
    fn access_line_contains_route_but_no_secrets() {
        let mut prepared = stub_prepared_without_account_id();
        prepared.upstream_key = "sk-fixture-secret-key".into();
        prepared.body_json =
            json!({"model": "gpt-test", "input": [{"content": "secret-body-text"}]});
        prepared.extra_headers.insert(
            "authorization",
            "Bearer sk-fixture-header-token".parse().unwrap(),
        );
        prepared.is_stream = true;
        let fields = crate::http::access_log::AccessFields::from_prepared(&prepared);
        let line = crate::http::access_log::access_line(Some(&fields), 200, 12, 345);
        assert_eq!(
            line,
            "access model=gpt-test provider=codex protocol=OpenAiResponses \
             upstream_model=gpt-test stream=true status=200 first_byte_ms=12 total_ms=345"
        );
        for secret in ["sk-fixture", "secret-body", "Bearer", "authorization"] {
            assert!(!line.contains(secret), "泄露 {secret}: {line}");
        }
        assert_eq!(
            crate::http::access_log::access_line(None, 401, 3, 3),
            "access status=401 first_byte_ms=3 total_ms=3"
        );
    }

    #[test]
    fn auth_retry_gates_see_retry_status_not_initial_401() {
        // 真实覆盖在 deliver_response:401 刷新重试后 `status = retry.status`,
        // 门禁(400/422)看到最终码;首发 401 本身不触发任何门禁。
        // 本测仅钉住门禁谓词的上界:400 命中、401 不命中。
        // 钉住 deliver 那行赋值需 OAuth 刷新 + 两跳 mock 上游,留给集成测。
        let retry = axum::http::StatusCode::BAD_REQUEST;
        assert!(
            crate::http::unfit::detect_unfit_from_error(
                retry.as_u16(),
                r#"{"error":{"message":"unsupported response_format"}}"#
            )
            .is_some()
        );
        assert!(
            crate::http::unfit::detect_unfit_from_error(
                axum::http::StatusCode::UNAUTHORIZED.as_u16(),
                r#"{"error":{"message":"unsupported response_format"}}"#
            )
            .is_none()
        );
    }

    /// Codex 401 helper:无 chatgpt-account-id → 插入后须 reencode 为 zstd。
    /// 删掉 helper 内 reencode 调用会使本测变红。
    #[tokio::test]
    async fn apply_codex_account_id_enables_zstd_when_header_was_absent() {
        let mut prepared = stub_prepared_without_account_id();
        prepared.reencode_body().await.unwrap();
        let plain = prepared.encoded_body.clone();
        assert!(!plain.is_empty());
        assert!(serde_json::from_slice::<Value>(&plain).is_ok());

        prepared
            .apply_codex_account_id_after_refresh("acct-1")
            .await
            .unwrap();
        assert!(prepared.extra_headers.contains_key("chatgpt-account-id"));
        let compressed = prepared.encoded_body.clone();
        assert_ne!(plain, compressed);
        let decoded = zstd::stream::decode_all(&compressed[..]).expect("should be zstd");
        assert_eq!(decoded.as_slice(), plain.as_ref());
    }

    /// 已有 chatgpt-account-id 时只更新头,不触发 reencode(compress 未翻转)。
    #[tokio::test]
    async fn apply_codex_account_id_skips_reencode_when_header_present() {
        let mut prepared = stub_prepared_without_account_id();
        prepared.extra_headers.insert(
            axum::http::HeaderName::from_static("chatgpt-account-id"),
            "acct-old".parse().unwrap(),
        );
        prepared.reencode_body().await.unwrap();
        let before = prepared.encoded_body.clone();
        assert!(zstd::stream::decode_all(&before[..]).is_ok());

        prepared
            .apply_codex_account_id_after_refresh("acct-new")
            .await
            .unwrap();
        assert_eq!(
            prepared
                .extra_headers
                .get("chatgpt-account-id")
                .and_then(|v| v.to_str().ok()),
            Some("acct-new")
        );
        assert_eq!(prepared.encoded_body, before);
    }

    /// 空 account_id 为 no-op(不插头、不 reencode)。
    #[tokio::test]
    async fn apply_codex_account_id_empty_is_noop() {
        let mut prepared = stub_prepared_without_account_id();
        prepared.reencode_body().await.unwrap();
        let before = prepared.encoded_body.clone();
        prepared
            .apply_codex_account_id_after_refresh("")
            .await
            .unwrap();
        assert!(!prepared.extra_headers.contains_key("chatgpt-account-id"));
        assert_eq!(prepared.encoded_body, before);
    }
}
