//! 默认档位(reqwest + rustls)回环基线:真实 `build_default_client` 发出的 ClientHello
//! 必须算出下面钉住的 JA4 与扩展排序后的 JA3。只读第一个 ClientHello 就断开,不做握手、不联网。
//! reqwest / rustls 升级或默认档位构建改动导致 Hello 漂移时这里会红。
//!
//! rustls 每次握手随机打乱扩展顺序,原始 JA3 哈希不稳定;JA4 本身按排序算,
//! JA3 这里比较扩展排序后的串(其余字段保持线上顺序)。

mod common;

use ccextra_server::upstream::build_default_client;

/// 2026-12-15 基线(reqwest 0.13.5 / rustls 0.23.46 aws-lc-rs);ALPN h2 + http/1.1。
const DEFAULT_TARGET_JA4: &str = "t13d1011h2_61a7ad8aa9b6_0d308c48d2a3";
const DEFAULT_TARGET_JA3_SORTED: &str = "771,4866-4865-4867-49196-49195-52393-49200-49199-52392-255,0-5-10-11-13-16-23-35-43-45-51,29-23-24-4588,0";

/// JA3 的扩展字段按数值排序,其余字段不动。
fn sort_ja3_extensions(ja3: &str) -> String {
    let mut fields: Vec<String> = ja3.split(',').map(str::to_owned).collect();
    let mut exts: Vec<u16> = fields[2].split('-').map(|e| e.parse().unwrap()).collect();
    exts.sort_unstable();
    fields[2] = exts
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join("-");
    fields.join(",")
}

async fn assert_client_hello_matches_baseline(no_redirect: bool) {
    // 多抓几次:扩展顺序随机,排序后必须恒定
    for _ in 0..3 {
        let client = build_default_client("direct", no_redirect).unwrap();
        let (ja3, ja4, ja4_r) = common::capture_fingerprint(|url| async move {
            let _ = client.get(url).send().await;
        })
        .await;
        assert_eq!(ja4, DEFAULT_TARGET_JA4, "JA4 drift; ja4_r={ja4_r}");
        assert_eq!(
            sort_ja3_extensions(&ja3),
            DEFAULT_TARGET_JA3_SORTED,
            "JA3 drift; ja3={ja3}"
        );
    }
}

#[tokio::test]
async fn default_lane_client_hello_matches_baseline() {
    assert_client_hello_matches_baseline(false).await;
}

#[tokio::test]
async fn default_lane_no_redirect_client_hello_matches_baseline() {
    assert_client_hello_matches_baseline(true).await;
}
