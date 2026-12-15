//! 上游传输层:双栈响应体、出站头 scrub、等响应头超时、死连接分类。

use std::time::Duration;

use axum::http::HeaderMap;
use axum::http::header::{ACCEPT, CONTENT_TYPE, HeaderValue, USER_AGENT};

/// 上游请求结果(默认 reqwest 或 Claude Bun 指纹 wreq)。
#[derive(Debug)]
pub struct UpstreamResponse {
    pub status: reqwest::StatusCode,
    pub body: UpstreamBody,
}

/// 双栈响应体:默认车道 reqwest,Claude TLS fingerprint lane (wreq/BoringSSL)。
#[derive(Debug)]
pub enum UpstreamBody {
    Reqwest(reqwest::Response),
    Wreq(wreq::Response),
}

impl UpstreamBody {
    pub fn headers(&self) -> &axum::http::HeaderMap {
        match self {
            Self::Reqwest(r) => r.headers(),
            Self::Wreq(r) => r.headers(),
        }
    }

    pub fn bytes_stream(
        self,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send>>
    {
        use futures::StreamExt;
        match self {
            Self::Reqwest(r) => Box::pin(
                r.bytes_stream()
                    .map(|item| item.map_err(std::io::Error::other)),
            ),
            Self::Wreq(r) => Box::pin(
                r.bytes_stream()
                    .map(|item| item.map_err(std::io::Error::other)),
            ),
        }
    }
}

/// 出站头 scrub(两条车道共用):去掉 append 叠头/客户端默认多余头,保留鉴权与协议必需头。
///
/// - `Content-Type`:请求构建是 append;透传+显式声明会双头,一律折叠为单一
///   `application/json`(本路径 body 均为 JSON;有意丢掉 charset 等参数,与上游显式声明对齐)。
/// - `Accept`:缺省或 `*/*` → `application/json`;SSE / 入站透传的非 `*/*` Accept 原样保留。
/// - 多值 `Accept` / `User-Agent`:保留首个,去掉叠出来的重复项。
fn scrub_outbound_headers(headers: &mut HeaderMap) {
    if headers.contains_key(CONTENT_TYPE) {
        // 有意规范为裸 application/json(丢 charset 等),与显式声明一致
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }

    let accept_count = headers.get_all(ACCEPT).iter().count();
    if accept_count == 0 {
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    } else if accept_count > 1 {
        let first = headers.get(ACCEPT).expect("accept present").clone();
        headers.insert(ACCEPT, first);
    }
    // 单值或折叠后的首值若仍是 */*,视同缺省
    if headers.get(ACCEPT).and_then(|v| v.to_str().ok()) == Some("*/*") {
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    }

    if headers.get_all(USER_AGENT).iter().count() > 1 {
        let first = headers.get(USER_AGENT).expect("user-agent present").clone();
        headers.insert(USER_AGENT, first);
    }
}

pub(crate) async fn send_with_timeout_wreq(
    request: wreq::RequestBuilder,
    wait: Duration,
) -> anyhow::Result<wreq::Response> {
    let (client, built) = request.build_split();
    let mut built = built.map_err(|e| anyhow::anyhow!("构建 fingerprint 上游请求失败: {e}"))?;
    scrub_outbound_headers(built.headers_mut());
    match tokio::time::timeout(wait, client.execute(built)).await {
        Ok(Ok(resp)) => Ok(resp),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Err(anyhow::anyhow!("上游请求超时 ({}s)", wait.as_secs())),
    }
}

/// send() 等到响应头,上限 `wait`(流式 60s / 非流 600s,见 [`header_wait`])。
/// 流式之后读 body 走 chunk idle,不套 Client::timeout。
/// 发送前 scrub 出站头(双 Content-Type / 默认 Accept: */* 等)。
pub(crate) async fn send_with_timeout(
    request: reqwest::RequestBuilder,
    wait: Duration,
) -> anyhow::Result<reqwest::Response> {
    let (client, built) = request.build_split();
    let mut built = built.map_err(|e| anyhow::anyhow!("构建上游请求失败: {e}"))?;
    scrub_outbound_headers(built.headers_mut());
    match tokio::time::timeout(wait, client.execute(built)).await {
        Ok(Ok(resp)) => Ok(resp),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Err(anyhow::anyhow!("上游请求超时 ({}s)", wait.as_secs())),
    }
}

/// 连接失效:立即额外尝试一次,不耗 3s 重试预算。
/// send()/等响应头 SEND_TIMEOUT 不走这里,避免真慢被放大成双倍空等。
/// 普通建连失败/建连超时(reqwest/wreq is_timeout)不是死连接:不得进入内部
/// 快速重试(否则单 URL 建连超时被放大成约 20s),交给外层 URL fallback。
pub(super) fn is_stale_connection(err: &anyhow::Error) -> bool {
    let (is_connect, is_timeout) = if let Some(e) = err.downcast_ref::<reqwest::Error>() {
        (e.is_connect(), e.is_timeout())
    } else if let Some(e) = err.downcast_ref::<wreq::Error>() {
        (e.is_connect(), e.is_timeout())
    } else {
        (false, false)
    };
    // wreq 提供显式 connection-reset 标志时,即使 Display 不含 "reset" 也按 stale 处理
    // (仍受 connect/timeout 优先否决约束)。
    if !is_connect
        && !is_timeout
        && let Some(e) = err.downcast_ref::<wreq::Error>()
        && e.is_connection_reset()
    {
        return true;
    }
    stale_by_classification(is_connect, is_timeout, err)
}

/// 分类优先级:显式 connect/timeout 标志先判——建连失败/建连超时一律非
/// stale,即使消息含 reset 字样;其余沿错误链匹配复用连接死亡特征。
/// reqwest 的 Display 不含 source,须遍历整条错误链找 hyper/io 层消息。
fn stale_by_classification(is_connect: bool, is_timeout: bool, err: &anyhow::Error) -> bool {
    if is_connect || is_timeout {
        return false;
    }
    err.chain().any(|cause| {
        let msg = cause.to_string().to_ascii_lowercase();
        msg.contains("connection reset")
            || msg.contains("broken pipe")
            || msg.contains("connection closed")
            || msg.contains("error 54")
            || msg.contains("error 32")
            || msg.contains("error 104")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderName;

    fn headers(pairs: &[(HeaderName, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(name.clone(), HeaderValue::from_str(value).unwrap());
        }
        map
    }

    fn values<'a>(map: &'a HeaderMap, name: &HeaderName) -> Vec<&'a str> {
        map.get_all(name)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect()
    }

    #[test]
    fn test_scrub_collapses_duplicate_content_type_and_default_accept() {
        let mut map = headers(&[
            (CONTENT_TYPE, "application/json; charset=utf-8"),
            (CONTENT_TYPE, "application/json"),
            (USER_AGENT, "claude-cli/test"),
        ]);
        scrub_outbound_headers(&mut map);
        assert_eq!(values(&map, &CONTENT_TYPE), ["application/json"]);
        assert_eq!(values(&map, &ACCEPT), ["application/json"]);
        assert_eq!(values(&map, &USER_AGENT), ["claude-cli/test"]);
    }

    #[test]
    fn test_scrub_preserves_intentional_accept() {
        let mut map = headers(&[
            (ACCEPT, "text/event-stream"),
            (CONTENT_TYPE, "application/json"),
        ]);
        scrub_outbound_headers(&mut map);
        assert_eq!(values(&map, &ACCEPT), ["text/event-stream"]);
    }

    #[test]
    fn test_scrub_replaces_star_accept() {
        let mut map = headers(&[(ACCEPT, "*/*"), (CONTENT_TYPE, "application/json")]);
        scrub_outbound_headers(&mut map);
        assert_eq!(values(&map, &ACCEPT), ["application/json"]);
    }

    #[test]
    fn test_scrub_keeps_first_of_duplicate_accept_and_user_agent() {
        let mut map = headers(&[
            (ACCEPT, "*/*"),
            (ACCEPT, "text/event-stream"),
            (USER_AGENT, "first/1"),
            (USER_AGENT, "second/2"),
        ]);
        scrub_outbound_headers(&mut map);
        // 首值 */* 折叠后仍视同缺省
        assert_eq!(values(&map, &ACCEPT), ["application/json"]);
        assert_eq!(values(&map, &USER_AGENT), ["first/1"]);
        assert!(!map.contains_key(CONTENT_TYPE), "无 body 类型时不凭空补");
    }

    #[test]
    fn test_stale_connection_detects_reset_not_timeout_message() {
        assert!(is_stale_connection(&anyhow::anyhow!(
            "connection reset by peer"
        )));
        assert!(is_stale_connection(&anyhow::anyhow!("Broken pipe")));
        assert!(
            !is_stale_connection(&anyhow::anyhow!("上游请求超时 (60s)")),
            "send/等响应头超时不得进入死连接重试"
        );
        assert!(
            !is_stale_connection(
                &anyhow::anyhow!("error sending request").context("上游请求超时 (60s)")
            ),
            "错误链上的 SEND_TIMEOUT 文案也不得判 stale"
        );
        assert!(!is_stale_connection(&anyhow::anyhow!("invalid api key")));
        assert!(
            !is_stale_connection(&anyhow::anyhow!("request canceled")),
            "用户取消不得进入死连接重试"
        );
    }

    // ── B4:死连接重试分类 ─────────────────────────────────────────────

    #[test]
    fn test_stale_classification_flags_beat_string_match() {
        // 建连失败/建连超时标志优先:即使消息含 reset 字样也不算 stale
        assert!(!stale_by_classification(
            true,
            false,
            &anyhow::anyhow!("connection reset by peer")
        ));
        assert!(!stale_by_classification(
            false,
            true,
            &anyhow::anyhow!("connection reset by peer")
        ));
        // 无标志时按消息判 stale
        assert!(stale_by_classification(
            false,
            false,
            &anyhow::anyhow!("connection reset by peer")
        ));
        // 错误链深层消息也要能匹配(reqwest Display 不含 source)
        let chained = anyhow::anyhow!("connection closed before message completed")
            .context("error sending request");
        assert!(stale_by_classification(false, false, &chained));
    }
}
