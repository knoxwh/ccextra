//! Claude 指纹车道回环回归：真实 `build_fingerprint_client` 发出的 ClientHello
//!（`protocol: claude` 与官方透传 `anthropic_official` 共用此构建）
//! 必须算出 `TARGET_JA3_HASH` / `TARGET_JA4`。只读第一个 ClientHello 就断开，
//! 不做握手、不联网。btls / wreq 升级导致 Hello 漂移时这里会红。

mod common;

use ccextra_server::claude_tls_fp::{
    TARGET_JA3_HASH, TARGET_JA4, build_fingerprint_client, ja3_hash,
};

/// `no_redirect`:`protocol: claude` 用 false,官方透传 `official_client_for` 用 true;两者 Hello 须一致。
async fn assert_client_hello_matches_target(no_redirect: bool) {
    let client = build_fingerprint_client("direct", no_redirect).unwrap();
    let (ja3, ja4, ja4_r) = common::capture_fingerprint(|url| async move {
        let _ = client.get(url).send().await;
    })
    .await;
    assert_eq!(ja4, TARGET_JA4, "JA4 drift; ja4_r={ja4_r}");
    assert_eq!(ja3_hash(&ja3), TARGET_JA3_HASH, "JA3 drift; ja3={ja3}");
}

#[tokio::test]
async fn claude_lane_client_hello_matches_target() {
    assert_client_hello_matches_target(false).await;
}

#[tokio::test]
async fn official_passthrough_client_hello_matches_target() {
    assert_client_hello_matches_target(true).await;
}
