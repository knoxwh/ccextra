//! 出站 HTTP 后端:reqwest client 构建函数(建好即用,缓存在 `UpstreamClient`)。

mod default;

pub(crate) use default::build_control_plane_client;
pub(crate) use default::build_default_client;

use super::PoolKey;
use super::transport::HttpClient;

/// 按池键构建新 client(不缓存)。
pub(super) fn build(key: &PoolKey) -> anyhow::Result<HttpClient> {
    Ok(HttpClient(build_default_client(
        &key.proxy,
        key.no_redirect,
    )?))
}
