//! 默认车道后端:reqwest + rustls,ALPN 优先 h2、回落 HTTP/1.1。
//! 另含 OAuth 控制面(codex / xai 登录、刷新、发现)用的 client 构建。

use anyhow::Context;
use reqwest::Client;

use crate::upstream::{CONNECT_TIMEOUT, POOL_IDLE_TIMEOUT, TCP_KEEPALIVE};

/// 默认车道 client(reqwest + rustls):`(代理键, 是否禁 redirect)` → 新 client,不缓存。
/// `UpstreamClient` 按键缓存它;回环指纹测试(tests/default_fp_loopback.rs)直接驱动它。
pub fn build_default_client(proxy_key: &str, no_redirect: bool) -> anyhow::Result<Client> {
    let mut builder = Client::builder()
        // gzip/br/deflate/zstd feature 开启后默认自动解压;Claude 直通会显式
        // 带 Accept-Encoding(见 claude_passthrough_headers),与解压能力对齐
        // 限制单个 host 最大空闲连接数，防毒化池
        .pool_max_idle_per_host(4)
        // 池空闲 45s;流 chunk idle 为服务当前设置 180s,不是池寿命。
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
        // 建连超时 10s，防 DNS/TLS 握手卡死
        .connect_timeout(CONNECT_TIMEOUT)
        // TCP 层探活,防死连接滞留/中间设备静默断
        .tcp_keepalive(TCP_KEEPALIVE)
        // 禁 Nagle:SSE 首帧/心跳/delta 都是小包,不等积压直接发,压 TTFT
        .tcp_nodelay(true)
        // HTTP/2 探活与空闲 Ping，防静默掉线(对齐 grok shared_http)
        // 优先协商 HTTP/2，谈不上再走 HTTP/1.1（reqwest 默认 ALPN）
        .http2_keep_alive_interval(std::time::Duration::from_secs(15))
        .http2_keep_alive_timeout(std::time::Duration::from_secs(5))
        .http2_keep_alive_while_idle(true);
    if no_redirect {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }
    if proxy_key == "direct" {
        builder = builder.no_proxy();
    } else {
        let proxy =
            reqwest::Proxy::all(proxy_key).map_err(|e| anyhow::anyhow!("解析上游代理失败: {e}"))?;
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .map_err(|e| anyhow::anyhow!("构建上游 HTTP client 失败: {e}"))
}

/// OAuth 控制面 client(codex / xai):30s 总超时(对齐 CPA fetch 路径,防端点不可达时
/// 启动/reload 挂死);代理按 `ccextra_core::proxy::parse_proxy` 解析,未配置即报错,
/// 不继承环境变量或系统代理。调用方直接用 reqwest API(form / get / send)。
pub(crate) fn build_control_plane_client(
    proxy_url: Option<&str>,
    label: &str,
) -> anyhow::Result<Client> {
    let setting = ccextra_core::proxy::parse_proxy(proxy_url)
        .map_err(|e| anyhow::anyhow!("{label} OAuth 代理配置错误: {e}"))?;
    let builder = Client::builder().timeout(std::time::Duration::from_secs(30));
    let builder = match &setting {
        ccextra_core::proxy::ProxySetting::Direct => builder.no_proxy(),
        ccextra_core::proxy::ProxySetting::Url(url) => builder
            .proxy(reqwest::Proxy::all(url).with_context(|| format!("parse proxy URL {url}"))?),
    };
    builder
        .build()
        .with_context(|| format!("build {label} http client"))
}
