//! 出站 HTTP 后端:每个 TLS 档位一个 client 构建函数(建好即用,缓存在 `UpstreamClient`)。

mod bun;
mod default;

pub use bun::build_bun_client;
pub use default::build_default_client;
