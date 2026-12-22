use axum::{body::Body, http::header, response::Response};
use bytes::Bytes;
use ccextra_core::route::Protocol;

use crate::http::error::AppError;
use crate::http::retry::parse_retry_after;
use crate::sse::SseStreamPin;
use crate::upstream::UpstreamResponse;

use super::prepare::PreparedMessageRequest;
use super::relay::{
    build_stream_relay, initial_sse_error_message, is_initial_sse_error, next_business_frame,
    prepend_sse_frame,
};

pub(crate) enum ExecutedUpstream {
    Raw(Box<UpstreamResponse>),
    Preloaded {
        status: axum::http::StatusCode,
        stream: SseStreamPin,
    },
}

pub(crate) async fn execute_upstream_request(
    prepared: &mut PreparedMessageRequest,
    upstream_client: &crate::upstream::UpstreamClient,
    user_agents: &crate::http::UserAgentSet,
) -> Result<ExecutedUpstream, AppError> {
    // 单轮请求:429/5xx/网络错误在同轮内轮转多 base_url,耗尽后快速失败,
    // 末次上游错误原样返给客户端(Claude Code 自带退避重试,代理不代等)
    enum Out {
        Ok(UpstreamResponse),
        Fail(UpstreamResponse),
        Net(anyhow::Error),
    }
    let mut active_base_url: Option<String> = None;
    let outcome = 'round: {
        for (idx, base_url) in prepared.upstream_base_urls.iter().enumerate() {
            let has_next = idx + 1 < prepared.upstream_base_urls.len();
            match upstream_client
                .request_encoded(prepared.upstream_request(base_url, user_agents))
                .await
            {
                Ok(resp) => {
                    let status = resp.status;
                    // 429/5xx 轮转下一 base_url(429 对齐 codex retry_429: false 不本地重试,
                    // 5xx 此前直接放弃回退,现与网络错误同等对待)
                    if (status.as_u16() == 429 || status.is_server_error()) && has_next {
                        tracing::debug!(
                            status = status.as_u16(),
                            "上游可重试失败,回退到下一个 base_url: {}",
                            base_url
                        );
                        continue;
                    }
                    active_base_url = Some(base_url.clone());
                    if status.is_success() {
                        break 'round Out::Ok(resp);
                    }
                    break 'round Out::Fail(resp);
                }
                Err(e) => {
                    if has_next {
                        tracing::debug!("上游请求错误,回退到下一个 base_url: {}", base_url);
                        continue;
                    }
                    break 'round Out::Net(e);
                }
            }
        }
        unreachable!("base_urls 非空,循环内必 return/break")
    };
    prepared.active_base_url = active_base_url;
    let mut upstream = match outcome {
        Out::Ok(resp) | Out::Fail(resp) => resp,
        // 网络错误已轮转完全部 base_url:直接返给客户端,不本地退避重试
        Out::Net(e) => return Err(e.into()),
    };

    if prepared.is_stream
        && matches!(
            prepared.route.protocol,
            Protocol::OpenAiChat | Protocol::OpenAiResponses
        )
        && upstream.status.is_success()
    {
        for attempt in 0..=1 {
            let status = upstream.status;
            let mut out = build_stream_relay(prepared, upstream);
            // 首帧只认业务帧:跳过心跳注释帧,防 keepalive 骗过错误检测提前提交 200
            match next_business_frame(&mut out).await {
                Some(Ok(frame)) if !is_initial_sse_error(&frame) => {
                    return Ok(ExecutedUpstream::Preloaded {
                        status,
                        stream: prepend_sse_frame(Ok(frame), out),
                    });
                }
                bad_first => {
                    if attempt == 0 {
                        tracing::warn!(
                            protocol = ?prepared.route.protocol,
                            retry_attempt = attempt + 1,
                            "首帧转换失败，重试上游请求"
                        );
                        upstream = prepared.send_retry(upstream_client, user_agents).await?;
                        if !upstream.status.is_success() {
                            return Ok(ExecutedUpstream::Raw(Box::new(upstream)));
                        }
                        continue;
                    }
                    // 二次仍失败:不提交 200,转 502 HTTP 错误交客户端整回合重试
                    let msg = match &bad_first {
                        Some(Ok(frame)) => initial_sse_error_message(frame),
                        Some(Err(e)) => e.to_string(),
                        None => "上游流在首帧前结束".to_string(),
                    };
                    return Err(AppError::with_status(
                        axum::http::StatusCode::BAD_GATEWAY,
                        format!("上游首帧失败: {msg}"),
                    ));
                }
            }
        }
    }

    Ok(ExecutedUpstream::Raw(Box::new(upstream)))
}

pub(super) struct UpstreamErrorState {
    pub(super) status: axum::http::StatusCode,
    pub(super) bytes: Bytes,
    pub(super) truncated: bool,
    pub(super) retry_after: Option<std::time::Duration>,
}

impl UpstreamErrorState {
    pub(super) async fn from_response(resp: UpstreamResponse) -> Result<Self, AppError> {
        let status = resp.status;
        // Retry-After 透传给客户端(对齐 codex 把 server retry advice 透出给上层):
        // 429 快速失败后由客户端按上游声明退避,代理不代等
        let retry_after = parse_retry_after(resp.body.headers());
        let (bytes, truncated) =
            crate::limits::read_error_body_or_anthropic(resp.body, status).await?;
        Ok(Self {
            status,
            bytes,
            truncated,
            retry_after,
        })
    }

    /// 发起一次恢复重试:2xx 直接返回成功响应,非 2xx 原地刷新错误快照供后续门禁检查。
    pub(super) async fn retry(
        &mut self,
        prepared: &PreparedMessageRequest,
        upstream_client: &crate::upstream::UpstreamClient,
        user_agents: &crate::http::UserAgentSet,
    ) -> Result<Option<UpstreamResponse>, AppError> {
        let retry = prepared.send_retry(upstream_client, user_agents).await?;
        if retry.status.is_success() {
            return Ok(Some(retry));
        }
        *self = Self::from_response(retry).await?;
        Ok(None)
    }

    pub(super) fn is_bad_request_body(&self) -> bool {
        !self.truncated && (self.status.as_u16() == 400 || self.status.as_u16() == 422)
    }
}

pub(super) fn build_sse_response(
    status: axum::http::StatusCode,
    stream: SseStreamPin,
) -> Result<Response, AppError> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .map_err(|e| AppError::new(anyhow::anyhow!("构造流式响应失败: {e}")))
}
