//! 出站 HTTP 后端:每个 TLS 档位一个 client 构建函数(建好即用,缓存在 `UpstreamClient`)。

mod bun;
mod default;

use ccextra_core::route::TlsProfile;

pub use bun::build_bun_client;
pub(crate) use default::build_control_plane_client;
pub use default::build_default_client;

use super::PoolKey;
use super::transport::HttpClient;

/// 按池键构建新 client(不缓存)。
pub(super) fn build(key: &PoolKey) -> anyhow::Result<HttpClient> {
    Ok(match key.profile {
        TlsProfile::Default => {
            HttpClient::Default(build_default_client(&key.proxy, key.no_redirect)?)
        }
        TlsProfile::Bun => HttpClient::Bun(build_bun_client(&key.proxy, key.no_redirect)?),
    })
}
