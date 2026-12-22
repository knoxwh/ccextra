use axum::http::HeaderMap;
use ccextra_core::route::Protocol;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};

/// 诊断日志请求序号:与毫秒时间戳组合,避免并发请求覆盖同一文件。
static UPSTREAM_LOG_SEQUENCE: AtomicU64 = AtomicU64::new(0);

// ── 上游请求诊断落盘(配合 logs/upstream_request_*)────────

pub(crate) fn upstream_log_stem(session: &str, ts: u64, sequence: u64, protocol: &str) -> String {
    format!("{session}_{ts}_{sequence}.{protocol}")
}

/// 入站请求头是否含密钥,落盘时脱敏。
fn is_sensitive_header(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    matches!(
        n.as_str(),
        "authorization" | "proxy-authorization" | "cookie" | "set-cookie" | "x-api-key"
    ) || n.contains("api-key")
        || n.ends_with("-token")
        || n.ends_with("-secret")
}

fn header_value_text(value: &axum::http::HeaderValue) -> String {
    String::from_utf8_lossy(value.as_bytes()).into_owned()
}

/// 入站 HeaderMap → JSON(密钥字段写成 `[redacted]`;同名多值保留为数组)。
pub(crate) fn inbound_headers_json(headers: &HeaderMap) -> Value {
    let mut map = serde_json::Map::new();
    for (name, value) in headers.iter() {
        let key = name.as_str();
        let val = if is_sensitive_header(key) {
            "[redacted]".to_string()
        } else {
            header_value_text(value)
        };
        match map.get_mut(key) {
            Some(Value::Array(items)) => items.push(json!(val)),
            Some(existing) => {
                let first = existing.take();
                map.insert(key.to_string(), json!([first, val]));
            }
            None => {
                map.insert(key.to_string(), json!(val));
            }
        }
    }
    Value::Object(map)
}

/// 诊断落盘:`logging.request_body` 开启时把脱敏入站头与最终出站 body 写入日志目录。
pub(super) async fn dump_upstream_request(
    config_snapshot: &crate::http::ConfigSnapshot,
    headers: &HeaderMap,
    cc_session: Option<&str>,
    protocol: Protocol,
    body_json: &Value,
) {
    if !config_snapshot.runtime.logging.request_body {
        return;
    }
    let sess = cc_session
        .map(|s| s.chars().take(8).collect::<String>())
        .unwrap_or_else(|| "nosess".into());
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let proto = format!("{protocol:?}").to_lowercase();
    let request_seq = UPSTREAM_LOG_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let log_stem = upstream_log_stem(&sess, ts, request_seq, &proto);
    let log_dir = config_snapshot
        .runtime
        .logging
        .log_dir
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from("logs"));
    let dump_obj = json!({
        "inbound_headers": inbound_headers_json(headers),
        "upstream_body": body_json,
    });
    let path = log_dir.join(format!("upstream_request_{log_stem}.json"));
    let log_path = path.clone();
    let dumped = tokio::task::spawn_blocking(move || {
        let _ = std::fs::create_dir_all(&log_dir);
        serde_json::to_vec_pretty(&dump_obj)
            .ok()
            .and_then(|bytes| std::fs::write(&path, bytes).ok())
    })
    .await
    .ok()
    .flatten();
    if dumped.is_none() {
        tracing::warn!(path = %log_path.display(), "上游请求诊断信息落盘失败");
    }
}
