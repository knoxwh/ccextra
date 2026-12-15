//! Claude Code (Bun) TLS 指纹档案:采样常量、JA3 工具;client 构建见 `crate::upstream::build_bun_client`。
//!
//! Live peet probe: `cargo run -p ccextra-server --example peet_fp`.

mod profile;

pub use profile::{
    ALPN, CIPHERS_IANA, CLAUDE_CODE_VERSION, EC_POINT_FORMATS, EXTENSIONS, PROFILE_ID,
    PROFILE_JSON, RUNTIME, SUPPORTED_GROUPS, TARGET_JA3, TARGET_JA3_HASH, TARGET_JA4, ja3_hash,
    ja3_string, should_use_fingerprint_lane,
};
