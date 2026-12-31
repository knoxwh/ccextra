use super::*;
use crate::http::handlers::messages::*;
use crate::http::handlers::models::*;
use crate::upstream::UpstreamClient;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use ccextra_core::route::{Protocol, ProviderConfig};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::RwLock;
use tower::util::ServiceExt;

mod snapshot;

// 测试用默认 User-Agent 值
const TEST_CLAUDE_CLI: &str = "claude-cli/2.1.258";
const TEST_CODEX_TUI: &str = "codex_cli_rs/0.153.3 (Mac OS 26.6.2; arm64)";
const TEST_GROK_VERSION: &str = "1.0.46";

fn test_user_agents() -> UserAgentSet {
    UserAgentSet {
        claude_cli: Arc::new(TEST_CLAUDE_CLI.to_string()),
        codex_tui: Arc::new(TEST_CODEX_TUI.to_string()),
        grok_version: Arc::new(TEST_GROK_VERSION.to_string()),
    }
}

#[test]
fn upstream_log_stem_includes_request_sequence() {
    let first = upstream_log_stem("sessabcd", 123, 7, "openairesponses");
    let second = upstream_log_stem("sessabcd", 123, 8, "openairesponses");
    assert_ne!(first, second);
    assert_eq!(first, "sessabcd_123_7.openairesponses");
}

#[test]
fn inbound_headers_json_redacts_secrets_keeps_rest() {
    let mut headers = HeaderMap::new();
    headers.insert("x-api-key", "sk-live-secret".parse().unwrap());
    headers.insert("authorization", "Bearer abc".parse().unwrap());
    headers.insert("user-agent", "claude-cli/2.1.250".parse().unwrap());
    headers.insert("x-claude-code-session-id", "sess-1".parse().unwrap());
    headers.insert("anthropic-beta", "oauth-2025-04-20".parse().unwrap());
    let dumped = inbound_headers_json(&headers);
    assert_eq!(dumped["x-api-key"], "[redacted]");
    assert_eq!(dumped["authorization"], "[redacted]");
    assert_eq!(dumped["user-agent"], "claude-cli/2.1.250");
    assert_eq!(dumped["x-claude-code-session-id"], "sess-1");
    assert_eq!(dumped["anthropic-beta"], "oauth-2025-04-20");
}

#[test]
fn inbound_headers_json_keeps_duplicate_names() {
    let mut headers = HeaderMap::new();
    headers.append("x-extra", "one".parse().unwrap());
    headers.append("x-extra", "two".parse().unwrap());
    let dumped = inbound_headers_json(&headers);
    assert_eq!(dumped["x-extra"], json!(["one", "two"]));
}

#[test]
fn test_should_inject_prompt_cache_key_matrix() {
    // chat+grok 假
    assert!(!should_inject_prompt_cache_key(
        true,
        Protocol::OpenAiChat,
        "grok-4.6"
    ));
    assert!(!should_inject_prompt_cache_key(
        true,
        Protocol::OpenAiChat,
        "Grok-4.6"
    ));
    // responses+grok 真
    assert!(should_inject_prompt_cache_key(
        true,
        Protocol::OpenAiResponses,
        "grok-4.6"
    ));
    // chat+非 grok 真
    assert!(should_inject_prompt_cache_key(
        true,
        Protocol::OpenAiChat,
        "gpt-4"
    ));
    // 开关关一律假
    assert!(!should_inject_prompt_cache_key(
        false,
        Protocol::OpenAiChat,
        "gpt-4"
    ));
    assert!(!should_inject_prompt_cache_key(
        false,
        Protocol::OpenAiResponses,
        "grok-4.6"
    ));
    // 非 openai 假
    assert!(!should_inject_prompt_cache_key(
        true,
        Protocol::Claude,
        "grok-4.6"
    ));
}

#[test]
fn test_openai_outbound_model_invalid_payload_falls_back_in_body() {
    for protocol in [Protocol::OpenAiChat, Protocol::OpenAiResponses] {
        for invalid in [
            Value::String(String::new()),
            Value::String("  ".to_string()),
            Value::Null,
            Value::Bool(true),
        ] {
            let mut body = json!({"model": invalid});
            assert_eq!(
                resolve_outbound_model(&mut body, "grok-4.6", protocol),
                "grok-4.6"
            );
            assert_eq!(body["model"], "grok-4.6");
        }
    }
}

#[test]
fn test_non_openai_invalid_payload_model_keeps_body() {
    let mut body = json!({"model": null});
    assert_eq!(
        resolve_outbound_model(&mut body, "claude-opus-5", Protocol::Claude),
        "claude-opus-5"
    );
    assert!(body["model"].is_null());
}

#[test]
fn test_outbound_model_keeps_nonempty_payload_override() {
    let mut body = json!({"model": "grok-4.6"});
    assert_eq!(
        resolve_outbound_model(&mut body, "gpt-4", Protocol::OpenAiChat),
        "grok-4.6"
    );
    assert_eq!(body["model"], "grok-4.6");
}

fn mock_state() -> AppState {
    let providers_yaml = r#"
- name: test-claude
  protocol: claude
  base_url: "https://mock.example.com"
  key: sk-test
  models:
    - name: claude-opus-5
      alias: test-opus
- name: test-openai
  protocol: openai_chat
  base_url: "https://mock-openai.example.com"
  key: sk-openai
  proxy_url: "direct"
  models:
    - name: gpt-4
      alias: test-gpt
"#;
    let providers: Vec<ProviderConfig> = yaml_serde::from_str(providers_yaml).unwrap();
    let runtime = RuntimeConfig {
        normalize: NormalizeConfig {
            enabled: false,
            drift_detector: false,
            drift_tools_description: false,
        },
        logging: LoggingConfig {
            level: "info".into(),
            request_body: false,
            log_dir: None,
        },
        secret: None,
        upstream: UpstreamClient::new(Some("direct".into())),
        user_agents: test_user_agents(),
        thinking_registry: Arc::new(vec![]),
    };
    let config_snapshot = Arc::new(ConfigSnapshot {
        version: 1,
        providers,
        payload_rules: vec![],
        runtime,
    });
    AppState {
        config: Arc::new(RwLock::new(config_snapshot)),
        reload_lock: Arc::new(tokio::sync::Mutex::new(())),
        reload: reload_returning_secret(None),
        drift: DriftState::new(1000),
        replay_cache: crate::sse::replay_cache::ReplayCache::new(
            std::time::Duration::from_secs(3600),
            1024,
        ),
        kimi_thinking_replay_cache:
            crate::sse::kimi_thinking_replay_cache::KimiThinkingReplayCache::new(
                std::time::Duration::from_secs(3600),
                1024,
            ),
        last_input_tokens: Arc::new(std::sync::Mutex::new(
            crate::http::session_tokens::SessionTokenCache::new(),
        )),
    }
}

/// 首次上游 200 空流尚未向客户端输出时，应重试一次并转发第二次结果。
#[tokio::test]
async fn test_openai_responses_retries_empty_stream_before_output() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handler_attempts = Arc::clone(&attempts);
    let upstream = Router::new().route(
            "/responses",
            post(move || {
                let attempts = Arc::clone(&handler_attempts);
                async move {
                    let body = if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        String::new()
                    } else {
                        concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_retry\",\"model\":\"gpt-5\"}}\n\n",
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"retry ok\"}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_retry\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n"
                        )
                        .to_string()
                    };
                    ([(header::CONTENT_TYPE, "text/event-stream")], body)
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });

    let state = mock_state();
    let provider_yaml = format!(
        r#"
name: test-responses
protocol: openai_responses
base_url: "http://{upstream_addr}"
key: sk-test
proxy_url: "direct"
models:
  - name: gpt-5
    alias: test-responses
"#
    );
    let provider: ProviderConfig = yaml_serde::from_str(&provider_yaml).unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "test-responses",
                "max_tokens": 64,
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let response_body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    server.abort();

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(String::from_utf8_lossy(&response_body).contains("retry ok"));
}

/// 首帧 error:内部重试一次后仍是 error → 返回 502 anthropic error,
/// 不提交 200 SSE(客户端 Claude Code 收到干净 HTTP 状态才能整回合重试)。
#[tokio::test]
async fn test_openai_responses_first_frame_error_returns_502() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handler_attempts = Arc::clone(&attempts);
    let upstream = Router::new().route(
        "/responses",
        post(move || {
            let attempts = Arc::clone(&handler_attempts);
            async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"upstream boom\"}}\n\n",
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });

    let state = mock_state();
    let provider_yaml = format!(
        r#"
name: test-first-frame-error
protocol: openai_responses
base_url: "http://{upstream_addr}"
key: sk-test
proxy_url: "direct"
models:
  - name: gpt-5
    alias: test-first-frame-error
"#
    );
    let provider: ProviderConfig = yaml_serde::from_str(&provider_yaml).unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "test-first-frame-error",
                "max_tokens": 64,
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let response_body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    server.abort();

    // 内部重试一次,共 2 次上游命中
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let v: Value = serde_json::from_slice(&response_body).unwrap();
    assert_eq!(v["type"], "error");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("upstream boom")
    );
}

/// 多 URL 回退后的首帧重试必须打当前生效的 base_url,不倒退回已失败的 [0]。
#[tokio::test]
async fn test_first_frame_retry_uses_active_base_url() {
    let bad_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let good_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let bad_handler = Arc::clone(&bad_hits);
    let good_handler = Arc::clone(&good_hits);
    // bad:恒 503,触发同轮轮转到 good
    let bad = Router::new().route(
        "/responses",
        post(move || {
            let hits = Arc::clone(&bad_handler);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"error":{"message":"bad down"}}"#,
                )
            }
        }),
    );
    // good:首次命中返回首帧 error,第二次(send_retry)返回正常流
    let good = Router::new().route(
        "/responses",
        post(move || {
            let hits = Arc::clone(&good_handler);
            async move {
                let body = if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                    "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"first frame boom\"}}\n\n".to_string()
                } else {
                    concat!(
                        "event: response.created\n",
                        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_active\",\"model\":\"gpt-5\"}}\n\n",
                        "event: response.output_text.delta\n",
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"active ok\"}\n\n",
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_active\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n"
                    )
                    .to_string()
                };
                ([(header::CONTENT_TYPE, "text/event-stream")], body)
            }
        }),
    );
    let bad_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_addr = bad_listener.local_addr().unwrap();
    let bad_server = tokio::spawn(async move { axum::serve(bad_listener, bad).await.unwrap() });
    let good_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let good_addr = good_listener.local_addr().unwrap();
    let good_server = tokio::spawn(async move { axum::serve(good_listener, good).await.unwrap() });

    let state = mock_state();
    let provider: ProviderConfig = yaml_serde::from_str(&format!(
        "name: test-active-url\nprotocol: openai_responses\nbase_url: [http://{bad_addr}, http://{good_addr}]\nkey: sk-test\nproxy_url: direct\nmodels:\n  - name: gpt-5\n    alias: test-active-url\n"
    ))
    .unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "test-active-url",
                "max_tokens": 64,
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let response_body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    bad_server.abort();
    good_server.abort();

    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&response_body).contains("active ok"));
    // bad 只在轮转时命中一次,首帧重试不得倒退打 bad
    assert_eq!(bad_hits.load(Ordering::SeqCst), 1);
    // good:轮转轮一次 + 首帧重试一次
    assert_eq!(good_hits.load(Ordering::SeqCst), 2);
}

/// Claude 直通:越档 effort 在发上游前被钳制;`*claude*` 模型原样直通。
#[tokio::test]
async fn test_claude_passthrough_clamps_effort_before_upstream() {
    let captured = Arc::new(std::sync::Mutex::new(Value::Null));
    let handler_captured = Arc::clone(&captured);
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |body: axum::body::Bytes| {
            let captured = Arc::clone(&handler_captured);
            async move {
                *captured.lock().unwrap() = serde_json::from_slice(&body).unwrap_or(json!({}));
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    json!({
                        "id": "msg_1",
                        "type": "message",
                        "role": "assistant",
                        "model": "glm-5.3",
                        "content": [{"type": "text", "text": "ok"}],
                        "stop_reason": "end_turn",
                        "usage": {"input_tokens": 1, "output_tokens": 1}
                    })
                    .to_string(),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });

    let state = mock_state();
    let providers_yaml = format!(
        r#"
- name: test-bailian
  protocol: claude
  base_url: "http://{upstream_addr}"
  key: sk-test
  proxy_url: "direct"
  models:
    - name: glm-5.3
      alias: test-glm
    - name: claude-opus-5
      alias: test-claude-local
"#
    );
    let providers: Vec<ProviderConfig> = yaml_serde::from_str(&providers_yaml).unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .extend(providers);
    Arc::make_mut(&mut *state.config.write().await)
        .runtime
        .thinking_registry = Arc::new(vec![ccextra_core::thinking::ModelCapability {
        id: "glm-5.3".into(),
        reasoning_levels: vec!["low".into(), "high".into(), "max".into()],
        force_effort: None,
    }]);
    let app = app(state);

    // 非 Claude 模型:medium 越档,钳到 low(与 low/high 等距,tie 取低)
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "test-glm",
                "max_tokens": 64,
                "output_config": {"effort": "medium"},
                "system": [
                    {"type": "text", "text": "x-anthropic-billing-header: fp=abc"},
                    {"type": "text", "text": "# Memory\nPath: /tmp"}
                ],
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = captured.lock().unwrap().clone();
    assert_eq!(sent["model"], "glm-5.3");
    assert_eq!(sent["output_config"]["effort"], "low");
    assert_eq!(sent["messages"][0]["content"], "hi");
    // 计费指纹块被剥离,白名单段保留
    let sys = sent["system"].as_array().unwrap();
    assert_eq!(sys.len(), 1);
    assert!(sys[0]["text"].as_str().unwrap().contains("# Memory"));

    // Claude 模型:glob `*claude*` 跳过,越档 effort 与 system 原样直通
    let claude_identity = "You are Claude Code, Anthropic's official CLI for Claude.";
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "test-claude-local",
                "max_tokens": 64,
                "output_config": {"effort": "medium"},
                "system": claude_identity,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = captured.lock().unwrap().clone();
    assert_eq!(sent["model"], "claude-opus-5");
    assert_eq!(sent["output_config"]["effort"], "medium");
    assert_eq!(sent["system"], claude_identity);

    server.abort();
}

/// GPT Responses 在请求前剥离格式无效的 encrypted_content，避免触发 400 重试。
#[tokio::test]
async fn test_openai_responses_sanitizes_invalid_encrypted_content_before_request() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handler_attempts = Arc::clone(&attempts);
    let saw_encrypted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_trimmed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handler_encrypted = Arc::clone(&saw_encrypted);
    let handler_trimmed = Arc::clone(&saw_trimmed);
    let upstream = Router::new().route(
        "/responses",
        post(move |body: axum::body::Bytes| {
            let attempts = Arc::clone(&handler_attempts);
            let saw_encrypted = Arc::clone(&handler_encrypted);
            let saw_trimmed = Arc::clone(&handler_trimmed);
            async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                let parsed: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
                let has_enc = parsed
                    .get("input")
                    .and_then(|v| v.as_array())
                    .is_some_and(|items| {
                        items.iter().any(|item| {
                            item.get("type").and_then(|t| t.as_str()) == Some("reasoning")
                                && item.get("encrypted_content").is_some()
                        })
                    });
                if has_enc {
                    saw_encrypted.store(true, Ordering::SeqCst);
                    (
                        StatusCode::BAD_REQUEST,
                        [(header::CONTENT_TYPE, "application/json")],
                        json!({
                            "error": {
                                "type": "invalid_request_error",
                                "code": "invalid_encrypted_content",
                                "message": "invalid_encrypted_content"
                            }
                        })
                        .to_string(),
                    )
                } else {
                    saw_trimmed.store(true, Ordering::SeqCst);
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        json!({
                            "type": "response.completed",
                            "response": {
                                "id": "resp_trim",
                                "model": "gpt-5",
                                "output": [{
                                    "type": "message",
                                    "content": [{"type": "output_text", "text": "trimmed ok"}]
                                }],
                                "usage": {"input_tokens": 1, "output_tokens": 1}
                            }
                        })
                        .to_string(),
                    )
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });

    let state = mock_state();
    let provider_yaml = format!(
        r#"
name: test-responses-trim
protocol: openai_responses
base_url: "http://{upstream_addr}"
key: sk-test
proxy_url: "direct"
models:
  - name: gpt-5
    alias: test-responses-trim
"#
    );
    let provider: ProviderConfig = yaml_serde::from_str(&provider_yaml).unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "test-responses-trim",
                "max_tokens": 64,
                "stream": false,
                "messages": [
                    {"role": "assistant", "content": [
                        {"type": "thinking", "thinking": "t", "signature": "gAAAA-replay"}
                    ]},
                    {"role": "user", "content": "hi"}
                ]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let response_body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    server.abort();

    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert!(
        !saw_encrypted.load(Ordering::SeqCst),
        "首次请求不应带 encrypted_content"
    );
    assert!(
        saw_trimmed.load(Ordering::SeqCst),
        "请求应在发送前剥离无效 encrypted_content"
    );
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&response_body).contains("trimmed ok"));
}

#[tokio::test]
async fn test_openai_responses_retries_valid_encrypted_content_after_upstream_rejection() {
    const VALID: &str = "gAAAAAAAAAAAAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSYnKCkqKywtLi8wMTIzNDU2Nzg5Ojs8PT4_QA";
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let saw_encrypted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_trimmed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handler_attempts = Arc::clone(&attempts);
    let handler_encrypted = Arc::clone(&saw_encrypted);
    let handler_trimmed = Arc::clone(&saw_trimmed);
    let upstream = Router::new().route(
            "/responses",
            post(move |body: axum::body::Bytes| {
                let attempts = Arc::clone(&handler_attempts);
                let saw_encrypted = Arc::clone(&handler_encrypted);
                let saw_trimmed = Arc::clone(&handler_trimmed);
                async move {
                    let parsed: Value = serde_json::from_slice(&body).unwrap();
                    let has_encrypted = parsed["input"].as_array().unwrap().iter().any(|item| {
                        item["type"] == "reasoning" && item.get("encrypted_content").is_some()
                    });
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        saw_encrypted.store(has_encrypted, Ordering::SeqCst);
                        (
                            StatusCode::BAD_REQUEST,
                            [(header::CONTENT_TYPE, "application/json")],
                            r#"{"error":{"code":"invalid_encrypted_content"}}"#,
                        )
                    } else {
                        saw_trimmed.store(!has_encrypted, Ordering::SeqCst);
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/json")],
                            r#"{"type":"response.completed","response":{"id":"resp_retry","model":"gpt-5","output":[],"usage":{"input_tokens":1,"output_tokens":1}}}"#,
                        )
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let state = mock_state();
    let provider: ProviderConfig = yaml_serde::from_str(&format!(
            "name: test-responses-retry\nprotocol: openai_responses\nbase_url: http://{upstream_addr}\nkey: sk-test\nproxy_url: direct\nmodels:\n  - name: gpt-5\n    alias: test-responses-retry\n"
        ))
        .unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let app = app(state);
    let request = Request::builder()
            .uri("/v1/messages")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "model": "test-responses-retry", "max_tokens": 64, "stream": false,
                    "messages": [
                        {"role": "assistant", "content": [{"type": "thinking", "thinking": "t", "signature": VALID}]},
                        {"role": "user", "content": "hi"}
                    ]
                }))
                .unwrap(),
            ))
            .unwrap();
    let response = app.oneshot(request).await.unwrap();
    server.abort();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(saw_encrypted.load(Ordering::SeqCst));
    assert!(saw_trimmed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn test_openai_responses_retries_on_422_invalid_encrypted_content() {
    const VALID: &str = "gAAAAAAAAAAAAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSYnKCkqKywtLi8wMTIzNDU2Nzg5Ojs8PT4_QA";
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let saw_encrypted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_trimmed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handler_attempts = Arc::clone(&attempts);
    let handler_encrypted = Arc::clone(&saw_encrypted);
    let handler_trimmed = Arc::clone(&saw_trimmed);
    let upstream = Router::new().route(
            "/responses",
            post(move |body: axum::body::Bytes| {
                let attempts = Arc::clone(&handler_attempts);
                let saw_encrypted = Arc::clone(&handler_encrypted);
                let saw_trimmed = Arc::clone(&handler_trimmed);
                async move {
                    let parsed: Value = serde_json::from_slice(&body).unwrap();
                    let has_encrypted = parsed["input"].as_array().unwrap().iter().any(|item| {
                        item["type"] == "reasoning" && item.get("encrypted_content").is_some()
                    });
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        saw_encrypted.store(has_encrypted, Ordering::SeqCst);
                        (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            [(header::CONTENT_TYPE, "application/json")],
                            r#"{"error":{"code":"invalid_encrypted_content","message":"could not decrypt"}}"#,
                        )
                    } else {
                        saw_trimmed.store(!has_encrypted, Ordering::SeqCst);
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/json")],
                            r#"{"type":"response.completed","response":{"id":"resp_422_ok","model":"gpt-5","output":[],"usage":{"input_tokens":1,"output_tokens":1}}}"#,
                        )
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let state = mock_state();
    let provider: ProviderConfig = yaml_serde::from_str(&format!(
            "name: test-422-retry\nprotocol: openai_responses\nbase_url: http://{upstream_addr}\nkey: sk-test\nproxy_url: direct\nmodels:\n  - name: gpt-5\n    alias: test-422-retry\n"
        ))
        .unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let app = app(state);
    let request = Request::builder()
            .uri("/v1/messages")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "model": "test-422-retry", "max_tokens": 64, "stream": false,
                    "messages": [
                        {"role": "assistant", "content": [{"type": "thinking", "thinking": "t", "signature": VALID}]},
                        {"role": "user", "content": "hi"}
                    ]
                }))
                .unwrap(),
            ))
            .unwrap();
    let response = app.oneshot(request).await.unwrap();
    server.abort();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(
        saw_encrypted.load(Ordering::SeqCst),
        "首次请求应带 encrypted_content"
    );
    assert!(
        saw_trimmed.load(Ordering::SeqCst),
        "422 重试请求不应再带 encrypted_content"
    );
}

#[tokio::test]
async fn test_gpt_responses_strips_execute_only_payload_fields() {
    let captured: Arc<StdMutex<Option<Value>>> = Arc::new(StdMutex::new(None));
    let handler_captured = Arc::clone(&captured);
    let upstream = Router::new().route(
        "/responses",
        post(move |body: axum::body::Bytes| {
            let captured = Arc::clone(&handler_captured);
            async move {
                *captured.lock().unwrap() = Some(serde_json::from_slice(&body).unwrap());
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    json!({
                        "type": "response.completed",
                        "response": {
                            "id": "resp_final",
                            "model": "gpt-5",
                            "output": [],
                            "usage": {"input_tokens": 1, "output_tokens": 1}
                        }
                    })
                    .to_string(),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });

    let state = mock_state();
    let provider: ProviderConfig = yaml_serde::from_str(&format!(
        r#"
name: test-responses-final
protocol: openai_responses
base_url: "http://{upstream_addr}"
key: sk-test
proxy_url: "direct"
models:
  - name: gpt-5
    alias: test-responses-final
"#
    ))
    .unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    Arc::make_mut(&mut *state.config.write().await)
        .payload_rules
        .push(
            PayloadRule {
                models: vec!["test-responses-final".into()],
                protocol: Some(Protocol::OpenAiResponses),
                params: json!({
                    "previous_response_id": "resp_previous",
                    "generate": true,
                    "safety_identifier": "safe-id",
                    "stream_options": {"include_usage": true},
                    "prompt_cache_retention": "24h",
                    "temperature": 0.1
                })
                .as_object()
                .unwrap()
                .clone(),
                matchers: vec![],
            }
            .compiled(),
        );
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "test-responses-final",
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    server.abort();

    assert_eq!(response.status(), StatusCode::OK);
    let body = captured.lock().unwrap().clone().unwrap();
    for key in [
        "previous_response_id",
        "generate",
        "safety_identifier",
        "stream_options",
        "prompt_cache_retention",
        "temperature",
    ] {
        assert!(body.get(key).is_none(), "{key} 不应发往 GPT Responses");
    }
}

#[tokio::test]
async fn test_health_check() {
    let app = app(mock_state());
    let req = Request::builder()
        .uri("/health")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), 1024).await.unwrap();
    assert_eq!(body, "ok");
}

#[tokio::test]
async fn test_missing_model_field() {
    let app = app(mock_state());
    let body_json = json!({"messages": [{"role": "user", "content": "hi"}]});
    let req = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body_json).unwrap()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let body = to_bytes(resp.into_body(), 1024).await.unwrap();
    let body_json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body_json["type"], "error");
    assert_eq!(body_json["error"]["type"], "invalid_request_error");
    assert!(
        body_json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("缺少 model 字段")
    );
}

#[tokio::test]
async fn test_invalid_json() {
    let app = app(mock_state());
    let req = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from("{invalid json"))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let body = to_bytes(resp.into_body(), 1024).await.unwrap();
    let body_json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body_json["type"], "error");
    assert_eq!(body_json["error"]["type"], "invalid_request_error");
    assert!(
        body_json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("JSON 解析失败")
    );
}

#[tokio::test]
async fn test_model_not_found() {
    let app = app(mock_state());
    let body_json = json!({
        "model": "unknown-model",
        "messages": [{"role": "user", "content": "hi"}]
    });
    let req = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body_json).unwrap()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let body = to_bytes(resp.into_body(), 1024).await.unwrap();
    let body_json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body_json["type"], "error");
    assert_eq!(body_json["error"]["type"], "not_found_error");
    assert!(
        body_json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("未找到")
    );
}

#[test]
fn test_payload_override_wildcard() {
    let mut body = json!({"model": "glm-5.1", "max_tokens": 1024});
    let rules = vec![
        PayloadRule {
            models: vec!["*glm*".into()],
            protocol: Some(Protocol::OpenAiChat),
            params: {
                let mut map = serde_json::Map::new();
                map.insert("max_tokens".into(), json!(32000));
                map.insert("temperature".into(), json!(0.1));
                map
            },
            matchers: vec![],
        }
        .compiled(),
    ];
    apply_payload_overrides(&mut body, "glm-5.1", Protocol::OpenAiChat, &rules);
    assert_eq!(body["max_tokens"], 32000);
    assert_eq!(body["temperature"], 0.1);
}

#[test]
fn test_payload_override_protocol_gate() {
    // 规则限定 openai_chat,claude 直通不应注入
    let mut body = json!({"model": "glm-5.1", "max_tokens": 1024});
    let rules = vec![
        PayloadRule {
            models: vec!["*glm*".into()],
            protocol: Some(Protocol::OpenAiChat),
            params: {
                let mut map = serde_json::Map::new();
                map.insert("tool_stream".into(), json!(true));
                map
            },
            matchers: vec![],
        }
        .compiled(),
    ];
    apply_payload_overrides(&mut body, "glm-5.1", Protocol::Claude, &rules);
    assert!(body.get("tool_stream").is_none());
    assert_eq!(body["max_tokens"], 1024);
}

#[test]
fn test_payload_override_claude_requires_explicit_protocol() {
    // 无 protocol 字段的规则作用于 claude 直通:默认不注入
    let mut body = json!({"model": "evol-opus-5", "max_tokens": 1024});
    let rules = vec![
        PayloadRule {
            models: vec!["*evol*".into()],
            protocol: None,
            params: {
                let mut map = serde_json::Map::new();
                map.insert("max_tokens".into(), json!(32000));
                map
            },
            matchers: vec![],
        }
        .compiled(),
    ];
    apply_payload_overrides(&mut body, "evol-opus-5", Protocol::Claude, &rules);
    assert_eq!(
        body["max_tokens"], 1024,
        "claude 直通无 protocol 规则不注入"
    );

    // 显式声明 protocol: claude → 注入
    let rules2 = vec![
        PayloadRule {
            models: vec!["*evol*".into()],
            protocol: Some(Protocol::Claude),
            params: {
                let mut map = serde_json::Map::new();
                map.insert("max_tokens".into(), json!(32000));
                map
            },
            matchers: vec![],
        }
        .compiled(),
    ];
    apply_payload_overrides(&mut body, "evol-opus-5", Protocol::Claude, &rules2);
    assert_eq!(body["max_tokens"], 32000, "显式 claude 协议应注入");
}

#[test]
fn test_payload_override_no_match() {
    let mut body = json!({"model": "claude-opus", "max_tokens": 1024});
    let rules = vec![
        PayloadRule {
            models: vec!["*glm*".into()],
            protocol: None,
            params: {
                let mut map = serde_json::Map::new();
                map.insert("max_tokens".into(), json!(32000));
                map
            },
            matchers: vec![],
        }
        .compiled(),
    ];
    apply_payload_overrides(&mut body, "claude-opus", Protocol::OpenAiChat, &rules);
    assert_eq!(body["max_tokens"], 1024);
}

#[test]
fn test_payload_override_star_matches_all() {
    let mut body = json!({"model": "any-model"});
    let rules = vec![
        PayloadRule {
            models: vec!["*".into()],
            protocol: None,
            params: {
                let mut map = serde_json::Map::new();
                map.insert("temperature".into(), json!(0.5));
                map
            },
            matchers: vec![],
        }
        .compiled(),
    ];
    apply_payload_overrides(&mut body, "any-model", Protocol::OpenAiChat, &rules);
    assert_eq!(body["temperature"], 0.5);
}

#[tokio::test]
async fn test_models_endpoint() {
    let app = app(mock_state());
    let req = Request::builder()
        .uri("/v1/models")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), 1024).await.unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    let data = json["data"].as_array().unwrap();
    assert_eq!(data.len(), 2);
    assert_eq!(data[0]["id"], "test-opus");
    assert_eq!(data[0]["object"], "model");
    assert_eq!(data[0]["owned_by"], "test-claude");
    assert_eq!(data[0]["display_name"], "test-opus");
    assert_eq!(data[1]["id"], "test-gpt");
}

#[test]
fn test_build_models_list() {
    let providers_yaml = r#"
- name: p1
  protocol: claude
  base_url: "https://x.com"
  key: k
  models:
    - name: upstream-a
      alias: alias-a
- name: p2
  protocol: openai_chat
  base_url: "https://y.com"
  key: k
  models:
    - name: upstream-b
      alias: alias-b
    - name: upstream-c
      alias: alias-c
"#;
    let providers: Vec<ProviderConfig> = yaml_serde::from_str(providers_yaml).unwrap();
    let json = build_models_list(&providers);
    let data = json["data"].as_array().unwrap();
    assert_eq!(data.len(), 3);
    assert_eq!(data[0]["id"], "alias-a");
    assert_eq!(data[1]["id"], "alias-b");
    assert_eq!(data[2]["id"], "alias-c");
    assert_eq!(data[2]["owned_by"], "p2");
}

#[test]
fn test_build_models_list_custom_context() {
    let providers_yaml = r#"
- name: p1
  protocol: claude
  base_url: "https://x.com"
  key: k
  models:
    - name: upstream-a
      alias: alias-a
      max_input_tokens: 128000
      max_tokens: 32000
"#;
    let providers: Vec<ProviderConfig> = yaml_serde::from_str(providers_yaml).unwrap();
    let json = build_models_list(&providers);
    let data = json["data"].as_array().unwrap();
    assert_eq!(data[0]["max_input_tokens"], 128000);
    assert_eq!(data[0]["max_tokens"], 32000);
}

#[test]
fn test_build_models_list_default_context() {
    let providers_yaml = r#"
- name: p1
  protocol: claude
  base_url: "https://x.com"
  key: k
  models:
    - name: upstream-a
      alias: alias-a
"#;
    let providers: Vec<ProviderConfig> = yaml_serde::from_str(providers_yaml).unwrap();
    let json = build_models_list(&providers);
    let data = json["data"].as_array().unwrap();
    assert_eq!(data[0]["max_input_tokens"], 200000);
    assert_eq!(data[0]["max_tokens"], 64000);
}

#[tokio::test]
async fn test_secret_validation() {
    // 测试 secret 验证逻辑
    struct Case {
        name: &'static str,
        headers: HeaderMap,
        secret: Option<String>,
        expect_ok: bool,
    }

    let mut h_ok = HeaderMap::new();
    h_ok.insert("x-api-key", "s3cret".parse().unwrap());

    let mut h_wrong = HeaderMap::new();
    h_wrong.insert("x-api-key", "wrong".parse().unwrap());

    let mut bearer_ok = HeaderMap::new();
    bearer_ok.insert("authorization", "Bearer s3cret".parse().unwrap());

    let mut bearer_wrong = HeaderMap::new();
    bearer_wrong.insert("authorization", "Bearer wrong".parse().unwrap());

    let cases = vec![
        Case {
            name: "ok",
            headers: h_ok,
            secret: Some("s3cret".into()),
            expect_ok: true,
        },
        Case {
            name: "missing",
            headers: HeaderMap::new(),
            secret: Some("s3cret".into()),
            expect_ok: false,
        },
        Case {
            name: "wrong",
            headers: h_wrong,
            secret: Some("s3cret".into()),
            expect_ok: false,
        },
        Case {
            name: "bearer ok",
            headers: bearer_ok,
            secret: Some("s3cret".into()),
            expect_ok: true,
        },
        Case {
            name: "bearer wrong",
            headers: bearer_wrong,
            secret: Some("s3cret".into()),
            expect_ok: false,
        },
        Case {
            name: "disabled",
            headers: HeaderMap::new(),
            secret: None,
            expect_ok: true,
        },
    ];

    for case in cases {
        let result = check_secret(&case.headers, &case.secret).await;
        assert_eq!(
            result.is_ok(),
            case.expect_ok,
            "Failed at case: {}",
            case.name
        );
    }
}

#[tokio::test]
async fn test_models_requires_secret() {
    let state = mock_state();
    Arc::make_mut(&mut *state.config.write().await)
        .runtime
        .secret = Some("s3cret".into());
    let app = app(state);
    // 无 key → 401
    let req = Request::builder()
        .uri("/v1/models")
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    // 带 key → OK
    let req = Request::builder()
        .uri("/v1/models")
        .header("x-api-key", "s3cret")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

/// 构造带指定 secret 的 reload 闭包(providers 保持空,validate 必过)
fn reload_returning_secret(secret: Option<String>) -> ReloadFn {
    Arc::new(move || {
        let secret = secret.clone();
        Box::pin(async move {
            Ok(ReloadData {
                oauth_proxy: OAuthProxyConfig::default(),
                providers: vec![],
                payload_rules: vec![],
                normalize: NormalizeConfig {
                    enabled: false,
                    drift_detector: false,
                    drift_tools_description: false,
                },
                logging: LoggingConfig {
                    level: "info".into(),
                    request_body: false,
                    log_dir: None,
                },
                secret,
                proxy_url: None,
                user_agents: test_user_agents(),
                thinking_registry: Arc::new(vec![]),
            })
        })
    })
}

/// /reload 真正把新 secret 装进 RuntimeConfig:重载前无 key 放行,
/// 重载后同样请求应 401。删掉 handle_reload 里的 runtime 写入则失败。
#[tokio::test]
async fn test_reload_applies_new_secret() {
    let mut state = mock_state();
    assert!(state.config.read().await.runtime.secret.is_none());
    state.reload = reload_returning_secret(Some("sk-after-reload".into()));
    let app = app(state);

    let models_req = || {
        Request::builder()
            .uri("/v1/models")
            .body(Body::empty())
            .unwrap()
    };
    let before = app.clone().oneshot(models_req()).await.unwrap();
    assert_eq!(before.status(), StatusCode::OK, "重载前无 secret 应放行");

    let reload = Request::builder()
        .uri("/reload")
        .method("POST")
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(reload).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "/reload 应成功");

    let after = app.clone().oneshot(models_req()).await.unwrap();
    assert_eq!(
        after.status(),
        StatusCode::UNAUTHORIZED,
        "重载后新 secret 应生效"
    );
    let ok = Request::builder()
        .uri("/v1/models")
        .header("x-api-key", "sk-after-reload")
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(ok).await.unwrap().status(), StatusCode::OK);
}

/// /reload 替换 normalize 与全局代理:新 UpstreamClient 带上新 proxy_url。
#[tokio::test]
async fn test_reload_applies_normalize_and_proxy() {
    let mut state = mock_state();
    state.reload = Arc::new(|| {
        Box::pin(async {
            Ok(ReloadData {
                oauth_proxy: OAuthProxyConfig::default(),
                providers: vec![],
                payload_rules: vec![],
                normalize: NormalizeConfig {
                    enabled: true,
                    drift_detector: true,
                    drift_tools_description: false,
                },
                logging: LoggingConfig {
                    level: "debug".into(),
                    request_body: true,
                    log_dir: None,
                },
                secret: None,
                proxy_url: Some("socks5://127.0.0.1:1080".into()),
                user_agents: test_user_agents(),
                thinking_registry: Arc::new(vec![]),
            })
        })
    });
    let config = state.config.clone();
    let req = Request::builder()
        .uri("/reload")
        .method("POST")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app(state).oneshot(req).await.unwrap().status(),
        StatusCode::OK
    );

    let snapshot = config.read().await;
    let rt = &snapshot.runtime;
    assert!(rt.normalize.enabled, "normalize 应随 /reload 更新");
    assert!(rt.normalize.drift_detector);
    assert!(rt.logging.request_body, "logging 应随 /reload 更新");
    assert_eq!(
        rt.upstream.resolve_proxy_for_test(None),
        // socks5 规范化为 socks5h(代理端解析 DNS)
        "socks5h://127.0.0.1:1080",
        "全局代理应随 /reload 生效"
    );
}

/// 代理非法时 /reload 失败且保留旧配置(对齐 CPA proxyutil.Parse 报错语义)。
#[tokio::test]
async fn test_reload_rejects_invalid_proxy_keeps_old() {
    let mut state = mock_state();
    state.reload = Arc::new(|| {
        Box::pin(async {
            Ok(ReloadData {
                oauth_proxy: OAuthProxyConfig::default(),
                providers: vec![],
                payload_rules: vec![],
                normalize: NormalizeConfig {
                    enabled: false,
                    drift_detector: false,
                    drift_tools_description: false,
                },
                logging: LoggingConfig {
                    level: "info".into(),
                    request_body: false,
                    log_dir: None,
                },
                secret: None,
                proxy_url: Some("ftp://127.0.0.1:21".into()),
                user_agents: test_user_agents(),
                thinking_registry: Arc::new(vec![]),
            })
        })
    });
    let config = state.config.clone();
    let req = Request::builder()
        .uri("/reload")
        .method("POST")
        .body(Body::empty())
        .unwrap();
    // reload 约定:校验失败仍回 200,在 failed 中列出且 published=false
    let resp = app(state).oneshot(req).await.unwrap();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["published"], false, "{json}");
    let snapshot = config.read().await;
    assert_eq!(
        snapshot.runtime.upstream.resolve_proxy_for_test(None),
        "direct",
        "非法代理不得发布,旧配置保留"
    );
}

/// OAuth 凭证沿用全局代理:有启用凭证而全局缺失/非法时校验失败;无凭证或已禁用则放行。
#[test]
fn test_validate_oauth_proxy_requires_global_when_credentials_exist() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = |proxy: Option<&str>| OAuthProxyConfig {
        xai_auth_dir: Some(dir.path().to_path_buf()),
        proxy_url: proxy.map(Into::into),
        ..Default::default()
    };
    // 空目录:不需要全局代理
    cfg(None).validate_oauth_proxy().unwrap();
    let cred = dir.path().join("xai-a.json");
    std::fs::write(
        &cred,
        r#"{"access_token":"a","refresh_token":"r","disabled":true}"#,
    )
    .unwrap();
    cfg(None).validate_oauth_proxy().unwrap();
    std::fs::write(&cred, r#"{"access_token":"a","refresh_token":"r"}"#).unwrap();
    let err = cfg(None).validate_oauth_proxy().unwrap_err().to_string();
    assert!(err.contains("未配置代理"), "{err}");
    assert!(cfg(Some("")).validate_oauth_proxy().is_err());
    assert!(cfg(Some("ftp://x")).validate_oauth_proxy().is_err());
    cfg(Some("direct")).validate_oauth_proxy().unwrap();
    cfg(Some("socks5://127.0.0.1:1080"))
        .validate_oauth_proxy()
        .unwrap();
}

/// /reload:目录有 OAuth 凭证而全局代理缺失 → 不发布,保留旧快照。
#[tokio::test]
async fn test_reload_rejects_oauth_credentials_without_proxy() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("xai-a.json"),
        r#"{"access_token":"a","refresh_token":"r"}"#,
    )
    .unwrap();
    let auth_dir = dir.path().to_path_buf();
    let mut state = mock_state();
    state.reload = Arc::new(move || {
        let auth_dir = auth_dir.clone();
        Box::pin(async move {
            Ok(ReloadData {
                oauth_proxy: OAuthProxyConfig {
                    xai_auth_dir: Some(auth_dir),
                    ..Default::default()
                },
                providers: vec![],
                payload_rules: vec![],
                normalize: NormalizeConfig {
                    enabled: true,
                    drift_detector: false,
                    drift_tools_description: false,
                },
                logging: LoggingConfig {
                    level: "info".into(),
                    request_body: false,
                    log_dir: None,
                },
                secret: None,
                proxy_url: None,
                user_agents: test_user_agents(),
                thinking_registry: Arc::new(vec![]),
            })
        })
    });
    let config = state.config.clone();
    let version = config.read().await.version;
    let req = Request::builder()
        .uri("/reload")
        .method("POST")
        .body(Body::empty())
        .unwrap();
    let resp = app(state).oneshot(req).await.unwrap();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["published"], false, "{json}");
    assert!(json["failed"].to_string().contains("未配置代理"), "{json}");
    assert_eq!(config.read().await.version, version, "旧快照保留");
}

/// 上游等待释放信号时 reload 必须完成,不能依赖固定延迟制造并发窗口。
#[tokio::test]
async fn test_reload_completes_while_request_inflight() {
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    // 两个信号分别确认请求到达和允许上游返回;失败退出时自动取消任务。
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (req_tx, req_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        use tokio::io::AsyncReadExt;
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        assert!(sock.read(&mut buf).await.unwrap() > 0);
        req_tx.send(()).unwrap();
        release_rx.await.expect("reload 完成前不得释放上游");
        sock.write_all(
            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{}",
        )
        .await
        .unwrap();
    });

    let mut state = mock_state();
    // 让 test-claude 指向慢 mock
    Arc::make_mut(&mut *state.config.write().await).providers[0]
        .set_base_url_for_test(format!("http://{addr}"));

    state.reload = reload_returning_secret(None);

    let app = app(state);

    // 发起进行中请求,不 await 完成
    let inflight_app = app.clone();
    tasks.spawn(async move {
        let req = Request::builder()
            .uri("/v1/messages")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "model": "test-opus",
                    "stream": false,
                    "messages": [{"role": "user", "content": "hi"}]
                })
                .to_string(),
            ))
            .unwrap();
        let response = inflight_app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    });

    // 收到请求后再发 reload;上游仍在等待释放信号。
    tokio::time::timeout(std::time::Duration::from_secs(2), req_rx)
        .await
        .expect("等待上游收到请求超时")
        .expect("channel 异常");

    // /reload 应在 500ms 内完成,不被上游请求的锁阻塞
    let reload_req = Request::builder()
        .uri("/reload")
        .method("POST")
        .body(Body::empty())
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        app.oneshot(reload_req),
    )
    .await;
    let response = result
        .expect("/reload 超时:handle_messages 在上游请求期间仍持有配置读锁")
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    release_tx.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
    })
    .await
    .expect("释放上游后请求必须完成");
}

#[tokio::test]
async fn test_config_snapshot_is_the_only_request_configuration() {
    let state = mock_state();
    {
        let mut config = state.config.write().await;
        let snapshot = Arc::make_mut(&mut config);
        snapshot.providers.clear();
        snapshot.runtime.secret = Some("snapshot-key".into());
    }
    let response = app(state)
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .header("x-api-key", "snapshot-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["data"], json!([]), "删除的 provider 不得从旧镜像复活");
}

// ── to_anthropic_error 上游错误透传 ─────────────────────────────────

#[test]
fn upstream_error_openai_standard_shape() {
    // OpenAI 标准 {"error":{type,message}},透传 type 并映射
    let body = br#"{"error":{"type":"rate_limit_error","message":"You are sending requests too quickly"}}"#;
    let out: Value =
        serde_json::from_slice(&to_anthropic_error(body, StatusCode::TOO_MANY_REQUESTS)).unwrap();
    assert_eq!(out["error"]["type"], "rate_limit_error");
    assert_eq!(
        out["error"]["message"],
        "You are sending requests too quickly"
    );
}

#[test]
fn upstream_error_bailian_nested_message() {
    // 阿里云百炼:code/message 平铺,messages 是嵌套 JSON 字符串
    let body = br#"{"code":"Throttling.RateQuota","message":"{\"error\":{\"message\":\"The engine is currently overloaded, please try again later\",\"type\":\"EngineOverloadedError\",\"param\":null,\"code\":\"EngineOverloadedError\"}}"}"#;
    let out: Value =
        serde_json::from_slice(&to_anthropic_error(body, StatusCode::BAD_REQUEST)).unwrap();
    // EngineOverloadedError 含 overload → overloaded_error
    assert_eq!(out["error"]["type"], "overloaded_error");
    assert_eq!(
        out["error"]["message"],
        "The engine is currently overloaded, please try again later"
    );
}

#[test]
fn upstream_error_bailian_plain_code_message() {
    // code 含 quota → rate_limit_error;message 为普通字符串直接透传
    let body = br#"{"code":"Throttling.RateQuota","message":"limit exceeded"}"#;
    let out: Value =
        serde_json::from_slice(&to_anthropic_error(body, StatusCode::BAD_REQUEST)).unwrap();
    assert_eq!(out["error"]["type"], "rate_limit_error");
    assert_eq!(out["error"]["message"], "limit exceeded");
}

#[test]
fn upstream_error_bailian_invalid_auth_code() {
    // code 含 auth → authentication_error
    let body = br#"{"code":"InvalidApiKey","message":"invalid api key"}"#;
    let out: Value =
        serde_json::from_slice(&to_anthropic_error(body, StatusCode::BAD_REQUEST)).unwrap();
    assert_eq!(out["error"]["type"], "authentication_error");
    assert_eq!(out["error"]["message"], "invalid api key");
}

#[test]
fn upstream_error_unparseable_falls_back_to_raw() {
    // 非 JSON body:兜底 "upstream error"
    let out: Value = serde_json::from_slice(&to_anthropic_error(
        b"<html>502 bad gateway</html>",
        StatusCode::BAD_GATEWAY,
    ))
    .unwrap();
    assert_eq!(out["error"]["type"], "api_error");
    assert_eq!(out["error"]["message"], "<html>502 bad gateway</html>");
}

#[test]
fn upstream_error_official_types_kept_with_request_id() {
    // Anthropic 官方 type 原样保留,不受状态码兜底影响;顶层 request_id 保留
    for t in [
        "invalid_request_error",
        "authentication_error",
        "billing_error",
        "permission_error",
        "not_found_error",
        "conflict_error",
        "request_too_large",
        "rate_limit_error",
        "timeout_error",
        "api_error",
        "overloaded_error",
    ] {
        let body =
            json!({"type": "error", "error": {"type": t, "message": "m"}, "request_id": "req_1"})
                .to_string();
        let out: Value = serde_json::from_slice(&to_anthropic_error(
            body.as_bytes(),
            StatusCode::INTERNAL_SERVER_ERROR,
        ))
        .unwrap();
        assert_eq!(out["error"]["type"], t);
        assert_eq!(out["request_id"], "req_1");
    }
}

#[test]
fn upstream_error_type_falls_back_by_status() {
    // 无可识别 type:按状态码兜底(对齐 CPA claudeErrorTypeFromStatus)
    for (status, want) in [
        (StatusCode::PAYLOAD_TOO_LARGE, "request_too_large"),
        (StatusCode::GATEWAY_TIMEOUT, "timeout_error"),
        (StatusCode::BAD_REQUEST, "invalid_request_error"),
        (StatusCode::PAYMENT_REQUIRED, "billing_error"),
        (StatusCode::from_u16(529).unwrap(), "overloaded_error"),
    ] {
        let out: Value =
            serde_json::from_slice(&to_anthropic_error(b"<html>nginx</html>", status)).unwrap();
        assert_eq!(out["error"]["type"], want, "{status}");
        assert!(out.get("request_id").is_none());
    }
    // OpenAI 非官方 type(invalid_value)按 400 兜底
    let out: Value = serde_json::from_slice(&to_anthropic_error(
        br#"{"error":{"type":"invalid_value","message":"bad"}}"#,
        StatusCode::BAD_REQUEST,
    ))
    .unwrap();
    assert_eq!(out["error"]["type"], "invalid_request_error");
}

const GOOGLE_429_RETRY_INFO: &str = r#"{"error":{"code":429,"message":"exhausted","status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"29.2s"}]}}"#;

/// 单 base_url provider 回 429(可选 Retry-After 头),返回客户端看到的 retry-after
async fn retry_after_for_429(
    protocol: &str,
    upstream_retry_after: Option<&'static str>,
) -> Option<String> {
    let server =
        crate::test_support::TestServer::spawn(axum::Router::new().fallback(move || async move {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
            if let Some(ra) = upstream_retry_after {
                headers.insert(header::RETRY_AFTER, ra.parse().unwrap());
            }
            (
                StatusCode::TOO_MANY_REQUESTS,
                headers,
                GOOGLE_429_RETRY_INFO,
            )
        }))
        .await;
    let state = mock_state();
    let provider: ProviderConfig = yaml_serde::from_str(&format!(
        "name: rl\nprotocol: {protocol}\nbase_url: {}\nkey: sk-test\nproxy_url: direct\nmodels:\n  - name: model-x\n    alias: rl\n",
        server.url
    ))
    .unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let resp = post_test_request(state, "/v1/messages", "rl").await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    resp.headers()
        .get(header::RETRY_AFTER)
        .map(|v| v.to_str().unwrap().to_owned())
}

#[tokio::test]
async fn responses_429_upstream_retry_after_header_passes_through() {
    assert_eq!(
        retry_after_for_429("openai_responses", Some("7"))
            .await
            .as_deref(),
        Some("7")
    );
}

#[tokio::test]
async fn responses_429_body_retry_info_not_used_for_retry_after() {
    // 只透传上游 Retry-After 头,不从 body RetryInfo 推断
    assert_eq!(retry_after_for_429("openai_responses", None).await, None);
}

use crate::test_support::spawn_captured_server;

#[tokio::test]
async fn test_claude_relay_forwards_headers_and_overrides_auth() {
    let (server, captured) = spawn_captured_server("/v1/messages", StatusCode::OK, "{}").await;

    let state = mock_state();
    Arc::make_mut(&mut *state.config.write().await).providers[0]
        .set_base_url_for_test(server.url.clone());
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages?beta=true")
        .method("POST")
        .header("content-type", "application/json")
        .header("x-custom-header", "custom-value")
        .header("anthropic-beta", "beta-a")
        .header("anthropic-beta", "beta-b")
        .header("x-api-key", "inbound-key")
        .header("authorization", "Bearer inbound")
        .header("user-agent", "claude-code/inbound")
        .header("x-stainless-os", "MacOS")
        .header("connection", "x-remove-me")
        .header("x-remove-me", "remove-me")
        .body(Body::from(
            json!({
                "model": "test-opus",
                "max_tokens": 64,
                "stream": false,
                "messages": [{"role": "user", "content": "hi"}]
            })
            .to_string(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        captured.path_and_query().as_deref(),
        Some("/v1/messages?beta=true"),
        "Claude 直通应保留入站 query"
    );
    assert_eq!(
        captured.header("authorization").as_deref(),
        Some("Bearer sk-test")
    );
    assert_eq!(
        captured.header("x-custom-header").as_deref(),
        Some("custom-value")
    );
    assert_eq!(
        captured.header("x-stainless-os").as_deref(),
        Some("MacOS"),
        "最小直通应保留 Stainless"
    );
    assert_eq!(
        captured.header_values("anthropic-beta"),
        vec!["beta-a", "beta-b"]
    );
    assert_eq!(
        captured.header_values("user-agent"),
        vec!["claude-code/inbound"]
    );
    assert_eq!(
        captured.header_values("content-type"),
        vec!["application/json"],
        "入站 Content-Type 不得与 upstream 声明叠成双头"
    );
    assert_eq!(
        captured.header_values("accept"),
        vec!["application/json"],
        "未透传 Accept 时不得残留 reqwest 默认 */*"
    );
    assert!(!captured.has_header("x-api-key"));
    assert!(!captured.has_header("x-remove-me"));
    assert_eq!(
        captured.header("accept-encoding").as_deref(),
        Some("gzip, deflate, br, zstd"),
        "Claude 直通缺入站 AE 时应补 CLI/CPA 金样"
    );
    assert_eq!(captured.body()["model"], "claude-opus-5");
}

#[tokio::test]
async fn test_count_tokens_relay_uses_fallback_user_agent() {
    let (server, captured) = spawn_captured_server(
        "/v1/messages/count_tokens",
        StatusCode::OK,
        r#"{"input_tokens":123}"#,
    )
    .await;

    let state = mock_state();
    Arc::make_mut(&mut *state.config.write().await).providers[0]
        .set_base_url_for_test(server.url.clone());
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages/count_tokens")
        .method("POST")
        .header("content-type", "application/json")
        .header("x-custom-header", "custom-value")
        .header("anthropic-beta", "beta-a")
        .header("x-api-key", "inbound-key")
        .body(Body::from(
            json!({"model": "test-opus", "messages": []}).to_string(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024).await.unwrap();

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"input_tokens":123}"#);
    assert_eq!(
        captured.header("authorization").as_deref(),
        Some("Bearer sk-test")
    );
    assert_eq!(
        captured.header("x-custom-header").as_deref(),
        Some("custom-value")
    );
    assert_eq!(captured.header("anthropic-beta").as_deref(), Some("beta-a"));
    assert_eq!(captured.header_values("user-agent"), vec![TEST_CLAUDE_CLI]);
    assert!(!captured.has_header("x-api-key"));
}

/// count_tokens 转发上游时须把入站别名改写成 upstream_model
#[tokio::test]
async fn test_count_tokens_rewrites_model_to_upstream() {
    let (server, captured) = spawn_captured_server(
        "/v1/messages/count_tokens",
        StatusCode::OK,
        r#"{"input_tokens":7}"#,
    )
    .await;

    let state = mock_state();
    Arc::make_mut(&mut *state.config.write().await).providers[0]
        .set_base_url_for_test(server.url.clone());
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages/count_tokens")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"model": "test-opus", "messages": []}).to_string(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        captured.body()["model"],
        "claude-opus-5",
        "count_tokens 须转发 upstream_model 而非入站别名"
    );
}

/// count_tokens 空 base_url 列表须返回错误而非 panic
#[tokio::test]
async fn test_count_tokens_empty_base_url_rejected() {
    let state = mock_state();
    let provider: ProviderConfig = yaml_serde::from_str(
        "name: ct-empty\nprotocol: claude\nbase_url: []\nkey: sk-test\nmodels:\n  - name: claude-x\n    alias: ct-empty\n",
    )
    .unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let response = post_test_request(state, "/v1/messages/count_tokens", "ct-empty").await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["type"], "error");
    assert!(
        v["error"]["message"].as_str().unwrap().contains("base_url"),
        "got {v}"
    );
}

/// count_tokens 未知模型 → 404(ModelNotFound via AppError::from)
#[tokio::test]
async fn test_count_tokens_unknown_model_returns_404() {
    let state = mock_state();
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages/count_tokens")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"model": "definitely-not-a-model", "messages": []}).to_string(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["type"], "error");
    assert_eq!(v["error"]["type"], "not_found_error");
}

/// count_tokens 缺 model → 400
#[tokio::test]
async fn test_count_tokens_missing_model_returns_400() {
    let state = mock_state();
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages/count_tokens")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(json!({"messages": []}).to_string()))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["type"], "error");
    assert!(
        v["error"]["message"].as_str().unwrap().contains("model"),
        "got {v}"
    );
}

// ── B1:非流 body 有界读取接线 ───────────────────────────────────────

#[tokio::test]
async fn non_stream_body_limits_and_passthrough() {
    use crate::{
        limits::SUCCESS_BODY_LIMIT,
        test_support::{TestServer, padded_json},
    };
    for path in ["/v1/messages", "/v1/messages/count_tokens"] {
        for (status, len) in [
            (StatusCode::OK, 1024 * 1024),
            (StatusCode::OK, SUCCESS_BODY_LIMIT + 1),
            (StatusCode::UNAUTHORIZED, 300 * 1024),
            (StatusCode::TOO_MANY_REQUESTS, 300 * 1024),
            (StatusCode::INTERNAL_SERVER_ERROR, 300 * 1024),
        ] {
            // 截断前缀是合法 JSON,不能采用其中的结构化错误字段。
            let json = if status.is_success() {
                if path.ends_with("count_tokens") {
                    r#"{"input_tokens":42}"#
                } else {
                    r#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"hello"}]}"#
                }
            } else {
                r#"{"error":{"type":"rate_limit_error","message":"quota exceeded"}}"#
            };
            let payload = padded_json(json, len);
            let server = TestServer::reply(status, payload.clone()).await;
            let state = mock_state();
            Arc::make_mut(&mut *state.config.write().await).providers[0]
                .set_base_url_for_test(server.url.clone());
            let response = post_test_request(state, path, "test-opus").await;
            let expected = if len > SUCCESS_BODY_LIMIT {
                StatusCode::BAD_GATEWAY
            } else {
                status
            };
            assert_eq!(response.status(), expected, "{path} {status}");
            let bytes = to_bytes(response.into_body(), SUCCESS_BODY_LIMIT)
                .await
                .unwrap();
            if expected.is_success() {
                assert_eq!(bytes, payload, "直通须逐字节一致");
            } else {
                let error: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(
                    error["error"]["type"],
                    if path.ends_with("count_tokens") && status == StatusCode::UNAUTHORIZED {
                        "authentication_error"
                    } else {
                        "api_error"
                    }
                );
                if !status.is_success() {
                    assert!(
                        error["error"]["message"]
                            .as_str()
                            .unwrap()
                            .contains("已截断")
                    );
                }
            }
        }
    }
}

/// count_tokens 上游 429 响应 body 传输中断:保留 429,不升级为 500
#[tokio::test]
async fn test_count_tokens_error_body_transport_failure_preserves_429() {
    // 裸 TCP:回 429 头 + 声明 100000 字节但只发部分,随后断开
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let mut seen = 0;
        while seen < 4096 {
            let n = sock.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            seen += n;
            if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let head = "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\ncontent-length: 100000\r\n\r\n";
        sock.write_all(head.as_bytes()).await.unwrap();
        sock.write_all(&[b'e'; 64]).await.unwrap();
        sock.shutdown().await.unwrap();
    });

    let state = mock_state();
    Arc::make_mut(&mut *state.config.write().await).providers[0]
        .set_base_url_for_test(format!("http://{upstream_addr}"));
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages/count_tokens")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"model": "test-opus", "messages": []}).to_string(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    server.abort();

    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "传输失败不得把 429 改成 500"
    );
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["type"], "api_error");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("读取上游错误响应失败"),
        "消息应说明读取失败: {}",
        v["error"]["message"]
    );
}

#[tokio::test]
async fn test_chat_grok_headers_and_skips_prompt_cache_key() {
    let (server, captured) = spawn_captured_server(
        "/chat/completions",
        StatusCode::OK,
        json!({
            "id": "chatcmpl_grok",
            "model": "grok-4.6",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        })
        .to_string(),
    )
    .await;

    let state = mock_state();
    let provider_yaml = format!(
        r#"
name: test-grok-chat
protocol: openai_chat
base_url: "{}"
key: sk-test
proxy_url: "direct"
prompt_cache_key: true
models:
  - name: grok-4.6
    alias: test-grok-chat
"#,
        server.url
    );
    let provider: ProviderConfig = yaml_serde::from_str(&provider_yaml).unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .header("x-claude-code-session-id", "sess-abc-123")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "test-grok-chat",
                "max_tokens": 64,
                "stream": false,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();

    assert_eq!(status, StatusCode::OK);
    let ua = captured.header("user-agent").unwrap_or_default();
    assert!(
        ua.starts_with("grok-pager/1.0.46 grok-shell/1.0.46 ("),
        "UA 应为交互式 Grok CLI,实际 {ua}"
    );
    // 非官方 host:Token-Auth/mode/authenticateresponse 均不发(对齐 host gate)
    assert!(!captured.has_header("x-xai-token-auth"));
    assert!(!captured.has_header("x-grok-client-mode"));
    assert!(!captured.has_header("x-authenticateresponse"));
    assert_eq!(
        captured.header("x-grok-client-version").as_deref(),
        Some("1.0.46")
    );
    assert_eq!(
        captured.header("x-grok-client-identifier").as_deref(),
        Some("grok-pager")
    );
    assert_eq!(
        captured.header("x-grok-model-override").as_deref(),
        Some("grok-4.6")
    );
    assert_eq!(
        captured.header("x-grok-conv-id").as_deref(),
        Some("sess-abc-123")
    );
    assert!(!captured.has_header("x-grok-doom-loop-check"));
    assert!(!captured.has_header("x-grok-req-id"));
    assert!(!captured.has_header("x-grok-session-id"));
    assert!(!captured.has_header("x-grok-agent-id"));
    assert!(!captured.has_header("x-grok-turn-idx"));
    assert!(!captured.has_header("session-id"));
    assert!(!captured.has_header("thread-id"));
    assert!(
        captured.body().get("prompt_cache_key").is_none(),
        "chat+grok 开关开也不注入"
    );
}

#[tokio::test]
async fn test_responses_grok_still_injects_prompt_cache_key() {
    let (server, captured) = spawn_captured_server(
        "/responses",
        StatusCode::OK,
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_grok",
                "model": "grok-4.6",
                "output": [{
                    "type": "message",
                    "content": [{"type": "output_text", "text": "ok"}]
                }],
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }
        })
        .to_string(),
    )
    .await;

    let state = mock_state();
    let provider_yaml = format!(
        r#"
name: test-grok-responses
protocol: openai_responses
base_url: "{}"
key: sk-test
proxy_url: "direct"
prompt_cache_key: true
models:
  - name: grok-4.6
    alias: test-grok-responses
"#,
        server.url
    );
    let provider: ProviderConfig = yaml_serde::from_str(&provider_yaml).unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .header("x-claude-code-session-id", "sess-abc-123")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "test-grok-responses",
                "max_tokens": 64,
                "stream": false,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();

    assert_eq!(status, StatusCode::OK);
    let ua = captured.header("user-agent").unwrap_or_default();
    assert!(ua.starts_with("grok-pager/1.0.46 grok-shell/1.0.46 ("));
    assert!(!captured.has_header("x-xai-token-auth"));
    assert!(!captured.has_header("x-grok-client-mode"));
    assert!(!captured.has_header("x-authenticateresponse"));
    assert_eq!(
        captured.header("x-grok-doom-loop-check").as_deref(),
        Some("1024")
    );
    assert_eq!(
        captured.header("x-grok-conv-id").as_deref(),
        Some("sess-abc-123")
    );
    assert!(!captured.has_header("x-grok-req-id"));
    assert!(!captured.has_header("x-grok-session-id"));
    assert!(!captured.has_header("x-grok-agent-id"));
    assert!(!captured.has_header("x-grok-turn-idx"));
    assert_eq!(captured.body()["prompt_cache_key"], "sess-abc-123");
}

#[tokio::test]
async fn test_chat_payload_override_gpt_to_grok_uses_outbound_model() {
    let (server, captured) = spawn_captured_server(
        "/chat/completions",
        StatusCode::OK,
        json!({
            "id": "chatcmpl_override",
            "model": "grok-4.6",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        })
        .to_string(),
    )
    .await;

    let state = mock_state();
    let provider_yaml = format!(
        r#"
name: test-gpt-to-grok
protocol: openai_chat
base_url: "{}"
key: sk-test
proxy_url: "direct"
prompt_cache_key: true
models:
  - name: gpt-4
    alias: test-gpt-to-grok
"#,
        server.url
    );
    let provider: ProviderConfig = yaml_serde::from_str(&provider_yaml).unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let mut params = serde_json::Map::new();
    params.insert("model".into(), json!("grok-4.6"));
    Arc::make_mut(&mut *state.config.write().await)
        .payload_rules
        .push(
            PayloadRule {
                models: vec!["test-gpt-to-grok".into()],
                protocol: Some(Protocol::OpenAiChat),
                params,
                matchers: vec![],
            }
            .compiled(),
        );
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .header("x-claude-code-session-id", "sess-abc-123")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "test-gpt-to-grok",
                "max_tokens": 64,
                "stream": false,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();

    assert_eq!(status, StatusCode::OK);
    assert_eq!(captured.body()["model"], "grok-4.6");
    let ua = captured.header("user-agent").unwrap_or_default();
    assert!(
        ua.starts_with("grok-pager/1.0.46 grok-shell/1.0.46 ("),
        "UA 应为交互式 Grok CLI,实际 {ua}"
    );
    assert_eq!(
        captured.header("x-grok-model-override").as_deref(),
        Some("grok-4.6")
    );
    assert_eq!(
        captured.header("x-grok-conv-id").as_deref(),
        Some("sess-abc-123")
    );
    assert!(
        captured.body().get("prompt_cache_key").is_none(),
        "payload 改 grok 后 chat 不注入"
    );
}

#[tokio::test]
async fn test_chat_grok_preserves_inbound_prompt_cache_key() {
    let (server, captured) = spawn_captured_server(
        "/chat/completions",
        StatusCode::OK,
        json!({
            "id": "chatcmpl_key",
            "model": "grok-4.6",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        })
        .to_string(),
    )
    .await;

    let state = mock_state();
    let provider_yaml = format!(
        r#"
name: test-grok-chat-key
protocol: openai_chat
base_url: "{}"
key: sk-test
proxy_url: "direct"
prompt_cache_key: true
models:
  - name: grok-4.6
    alias: test-grok-chat-key
"#,
        server.url
    );
    let provider: ProviderConfig = yaml_serde::from_str(&provider_yaml).unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .header("x-claude-code-session-id", "sess-abc-123")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "test-grok-chat-key",
                "max_tokens": 64,
                "stream": false,
                "prompt_cache_key": "user-key",
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();

    assert_eq!(status, StatusCode::OK);
    assert_eq!(captured.body()["prompt_cache_key"], "user-key");
}

#[tokio::test]
async fn test_responses_preserves_inbound_prompt_cache_key() {
    let (server, captured) = spawn_captured_server(
        "/responses",
        StatusCode::OK,
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_key",
                "model": "grok-4.6",
                "output": [{
                    "type": "message",
                    "content": [{"type": "output_text", "text": "ok"}]
                }],
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }
        })
        .to_string(),
    )
    .await;

    let state = mock_state();
    let provider_yaml = format!(
        r#"
name: test-grok-responses-key
protocol: openai_responses
base_url: "{}"
key: sk-test
proxy_url: "direct"
prompt_cache_key: true
models:
  - name: grok-4.6
    alias: test-grok-responses-key
"#,
        server.url
    );
    let provider: ProviderConfig = yaml_serde::from_str(&provider_yaml).unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .header("x-claude-code-session-id", "sess-abc-123")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "test-grok-responses-key",
                "max_tokens": 64,
                "stream": false,
                "prompt_cache_key": "user-key",
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        captured.body()["prompt_cache_key"],
        "user-key",
        "入站 key 不改写成 session"
    );
}

/// 上游 429:不进退避重试(对齐 codex 传输层 retry_429: false),单次命中即返回;
/// Retry-After 头透传给客户端,由客户端按上游声明退避。
#[tokio::test]
async fn test_upstream_429_fails_fast_passes_retry_after() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handler_attempts = Arc::clone(&attempts);
    let upstream = Router::new().route(
        "/chat/completions",
        post(move || {
            let attempts = Arc::clone(&handler_attempts);
            async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    [
                        (header::CONTENT_TYPE, "application/json"),
                        (header::RETRY_AFTER, "7"),
                    ],
                    r#"{"error":{"type":"rate_limit_error","message":"rate limited"}}"#,
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let state = mock_state();
    let provider: ProviderConfig = yaml_serde::from_str(&format!(
            "name: test-429\nprotocol: openai_chat\nbase_url: http://{upstream_addr}\nkey: sk-test\nproxy_url: direct\nmodels:\n  - name: gpt-4\n    alias: test-429\n"
        ))
        .unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "test-429", "max_tokens": 64, "stream": false,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    server.abort();

    // 单次命中,无退避重试
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("7")
    );
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let err: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(err["type"], "error");
    assert_eq!(err["error"]["type"], "rate_limit_error");
}

/// 多 base_url 全部 5xx:每个地址各试一次,快速失败返回末次上游错误。
#[tokio::test]
async fn test_upstream_all_base_urls_5xx_returns_last_error() {
    use crate::test_support::TestServer;
    let first = TestServer::reply(
        StatusCode::SERVICE_UNAVAILABLE,
        r#"{"error":{"type":"api_error","message":"first down"}}"#,
    )
    .await;
    let last = TestServer::reply(
        StatusCode::INTERNAL_SERVER_ERROR,
        r#"{"error":{"type":"api_error","message":"last down"}}"#,
    )
    .await;

    let state = mock_state();
    let provider: ProviderConfig = yaml_serde::from_str(&format!(
        "name: test-all-5xx\nprotocol: openai_chat\nbase_url: [{}, {}]\nkey: sk-test\nproxy_url: direct\nmodels:\n  - name: gpt-4\n    alias: test-all-5xx\n",
        first.url, last.url
    ))
    .unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let attempts = state.config.read().await.runtime.upstream.attempts.clone();
    let response = post_test_request(state, "/v1/messages", "test-all-5xx").await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();

    // 末次上游错误决定状态;每个地址只打一次,不本地退避
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        *attempts.lock().unwrap(),
        [first.url.clone(), last.url.clone()]
    );
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["type"], "error");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("last down")
    );
}

/// 空 base_url 列表:prepare 阶段拒绝,返回 anthropic error 而非 panic。
#[tokio::test]
async fn test_empty_base_url_list_rejected() {
    let state = mock_state();
    let provider: ProviderConfig = yaml_serde::from_str(
        "name: test-empty-url\nprotocol: openai_chat\nbase_url: []\nkey: sk-test\nproxy_url: direct\nmodels:\n  - name: gpt-4\n    alias: test-empty-url\n",
    )
    .unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let response = post_test_request(state, "/v1/messages", "test-empty-url").await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["type"], "error");
    assert!(v["error"]["message"].as_str().unwrap().contains("base_url"));
}

/// 非 Claude 协议上游返回 200 但 body 非合法 JSON → 502 Anthropic error(不得原样透传)
#[tokio::test]
async fn test_non_claude_200_invalid_json_returns_502() {
    use crate::test_support::TestServer;
    let server = TestServer::reply(StatusCode::OK, b"not-json{".as_ref()).await;
    let state = mock_state();
    let provider: ProviderConfig = yaml_serde::from_str(&format!(
        "name: badjson\nprotocol: openai_chat\nbase_url: {}\nkey: sk-test\nproxy_url: direct\nmodels:\n  - name: gpt-4\n    alias: badjson\n",
        server.url
    ))
    .unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let response = post_test_request(state, "/v1/messages", "badjson").await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["type"], "error");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("响应无法转换为 Anthropic 形状"),
        "got {v}"
    );
}

/// 非 Claude 协议上游返回 200 + 合法 JSON 但形状不符(Chat 无 choices / Responses 无信封与 object)
/// → 502 Anthropic error,不得原样透传
#[tokio::test]
async fn test_non_claude_200_wrong_shape_json_returns_502() {
    use crate::test_support::TestServer;
    for (protocol, model) in [("openai_chat", "gpt-4"), ("openai_responses", "gpt-5")] {
        let server =
            TestServer::reply(StatusCode::OK, r#"{"error":{"message":"x"}}"#.as_bytes()).await;
        let state = mock_state();
        let provider: ProviderConfig = yaml_serde::from_str(&format!(
            "name: badshape\nprotocol: {protocol}\nbase_url: {}\nkey: sk-test\nproxy_url: direct\nmodels:\n  - name: {model}\n    alias: badshape\n",
            server.url
        ))
        .unwrap();
        Arc::make_mut(&mut *state.config.write().await)
            .providers
            .push(provider);
        let response = post_test_request(state, "/v1/messages", "badshape").await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{protocol}");
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["type"], "error", "{protocol}: {v}");
    }
}

async fn post_test_request(state: AppState, path: &str, model: &str) -> axum::response::Response {
    app(state)
        .oneshot(
            Request::builder()
                .uri(path)
                .method("POST")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model": model, "max_tokens": 64, "stream": false,
            "messages": [{"role": "user", "content": "hi"}]})
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn fallback_attempts_each_url_once() {
    use crate::test_support::TestServer;
    let good = TestServer::reply(StatusCode::OK,
        r#"{"id":"c1","choices":[{"message":{"role":"assistant","content":"fallback ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#).await;
    let limited = TestServer::reply(StatusCode::TOO_MANY_REQUESTS, "rate limited").await;
    let broken = TestServer::reply(StatusCode::INTERNAL_SERVER_ERROR, "boom").await;
    // 网络错误(拒连)、429、5xx 都在同轮轮转到下一个 base_url,各地址只试一次
    for first_url in [None, Some(limited.url.clone()), Some(broken.url.clone())] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let first =
            first_url.unwrap_or_else(|| format!("http://{}", listener.local_addr().unwrap()));
        let state = mock_state();
        let provider: ProviderConfig = yaml_serde::from_str(&format!(
            "name: fallback\nprotocol: openai_chat\nbase_url: [{first}, {}]\nkey: sk-test\nproxy_url: direct\nmodels:\n  - name: gpt-4\n    alias: fallback\n", good.url)).unwrap();
        Arc::make_mut(&mut *state.config.write().await)
            .providers
            .push(provider);
        let attempts = state.config.read().await.runtime.upstream.attempts.clone();
        drop(listener);
        let response = post_test_request(state, "/v1/messages", "fallback").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(*attempts.lock().unwrap(), [first, good.url.clone()]);
    }
}

/// 越过 `SEND_TIMEOUT`(生产 60s,测试 3s)才回响应头的上游:
/// 非流式应等到(600s 上限),流式仍按 `SEND_TIMEOUT` 截断。
async fn delayed_header_server(body: &'static str) -> crate::test_support::TestServer {
    crate::test_support::TestServer::spawn(axum::Router::new().fallback(move || async move {
        tokio::time::sleep(crate::upstream::SEND_TIMEOUT + std::time::Duration::from_secs(1)).await;
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            body,
        )
    }))
    .await
}

/// 注入单 base_url provider 后发 /v1/messages,返回状态码
async fn post_delayed(protocol: &str, upstream_model: &str, url: &str, stream: bool) -> StatusCode {
    let state = mock_state();
    let provider: ProviderConfig = yaml_serde::from_str(&format!(
        "name: delayed\nprotocol: {protocol}\nbase_url: {url}\nkey: sk-test\nproxy_url: direct\nmodels:\n  - name: {upstream_model}\n    alias: delayed\n"
    ))
    .unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    app(state)
        .oneshot(
            Request::builder()
                .uri("/v1/messages")
                .method("POST")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model": "delayed", "max_tokens": 64, "stream": stream,
                        "messages": [{"role": "user", "content": "hi"}]})
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn non_stream_waits_past_send_timeout_default_lane() {
    let server = delayed_header_server(
        r#"{"id":"c1","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
    )
    .await;
    assert_eq!(
        post_delayed("openai_chat", "gpt-4", &server.url, false).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn non_stream_waits_past_send_timeout_claude_relay() {
    let server = delayed_header_server(
        r#"{"id":"m1","type":"message","role":"assistant","model":"claude-x","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
    )
    .await;
    assert_eq!(
        post_delayed("claude", "claude-x", &server.url, false).await,
        StatusCode::OK
    );
}

/// /v1/messages 与 count_tokens 两个出口共用同一连接池键 (proxy, no_redirect)
#[tokio::test]
async fn claude_relay_messages_and_count_tokens_share_pool_key() {
    let server = crate::test_support::TestServer::spawn(
        axum::Router::new()
            .route(
                "/v1/messages",
                axum::routing::post(|| async {
                    axum::Json(
                        json!({"id":"m1","type":"message","role":"assistant","model":"claude-x",
                        "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn",
                        "usage":{"input_tokens":1,"output_tokens":1}}),
                    )
                }),
            )
            .route(
                "/v1/messages/count_tokens",
                axum::routing::post(|| async { axum::Json(json!({"input_tokens": 1})) }),
            ),
    )
    .await;
    let state = mock_state();
    let provider: ProviderConfig = yaml_serde::from_str(&format!(
        "name: relay\nprotocol: claude\nbase_url: {}\nkey: sk-test\nproxy_url: direct\nmodels:\n  - name: claude-x\n    alias: relay\n",
        server.url
    ))
    .unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    for path in ["/v1/messages", "/v1/messages/count_tokens"] {
        let status = app(state.clone())
            .oneshot(
                Request::builder()
                    .uri(path)
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"model": "relay", "max_tokens": 64,
                            "messages": [{"role": "user", "content": "hi"}]})
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(
            state.config.read().await.runtime.upstream.pooled_keys(),
            vec![crate::upstream::PoolKey {
                proxy: "direct".into(),
                no_redirect: false,
            }],
            "{path}"
        );
    }
}

#[tokio::test]
async fn stream_header_wait_times_out_at_send_timeout() {
    let server = delayed_header_server("{}").await;
    assert_eq!(
        post_delayed("openai_chat", "gpt-4", &server.url, true).await,
        StatusCode::REQUEST_TIMEOUT
    );
}

async fn spawn_captured_sse_server(
    route: &str,
    status: StatusCode,
    sse_body: impl Into<bytes::Bytes>,
) -> (
    crate::test_support::TestServer,
    crate::test_support::CapturedUpstream,
) {
    let captured = crate::test_support::CapturedUpstream::default();
    let cap = captured.clone();
    let sse_body = sse_body.into();
    let router = axum::Router::new().route(
        route,
        axum::routing::post(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap, body: bytes::Bytes| {
                let cap = cap.clone();
                let sse_body = sse_body.clone();
                async move {
                    cap.record_uri(&uri);
                    cap.record(headers, body);
                    (
                        status,
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        sse_body,
                    )
                }
            },
        ),
    );
    (
        crate::test_support::TestServer::spawn(router).await,
        captured,
    )
}

fn codex_sse_completed(id: &str, text: &str, input_tokens: u64) -> String {
    format!(
        "event: response.completed\ndata: {}\n\n",
        json!({
            "type": "response.completed",
            "response": {
                "id": id,
                "model": "gpt-5.6-terra",
                "output": [{
                    "type": "message",
                    "content": [{"type": "output_text", "text": text}]
                }],
                "usage": {"input_tokens": input_tokens, "output_tokens": 1}
            }
        })
    )
}

#[tokio::test]
async fn test_codex_provider_sends_account_id_header() {
    let (server, captured) = spawn_captured_sse_server(
        "/responses",
        StatusCode::OK,
        codex_sse_completed("resp_codex", "ok", 1),
    )
    .await;

    // fresh 凭证:运行时刷新直接命中,不触发网络
    let dir = tempfile::tempdir().unwrap();
    let cred = crate::codex::CodexCredential {
        r#type: "codex".to_string(),
        id_token: String::new(),
        access_token: "codex-access-token".to_string(),
        refresh_token: "codex-refresh-token".to_string(),
        account_id: "acct-123".to_string(),
        last_refresh: String::new(),
        email: "user@example.com".to_string(),
        plan_type: "pro".to_string(),
        expired: "2999-01-01T00:00:00Z".to_string(),
        disabled: false,
    };
    let cred_path = crate::codex::store::save(dir.path(), &cred).unwrap();

    let state = mock_state();
    let mut metadata = std::collections::HashMap::new();
    metadata.insert(
        "credential_path".to_string(),
        cred_path.to_string_lossy().to_string(),
    );
    metadata.insert("email".to_string(), "user@example.com".to_string());
    metadata.insert("account_id".to_string(), "acct-123".to_string());
    metadata.insert("provider_type".to_string(), "codex".to_string());
    let provider = ProviderConfig::new(
        "codex-user".to_string(),
        Protocol::OpenAiResponses,
        vec![server.url.clone()],
        "stale-key".to_string(),
        Some("direct".to_string()),
        false,
        vec![ccextra_core::route::ModelConfig {
            name: "gpt-5.6-terra".to_string(),
            alias: "codex-test".to_string(),
            max_input_tokens: None,
            max_tokens: None,
        }],
    )
    .with_metadata(metadata);
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "codex-test",
                "max_tokens": 64,
                "stream": false,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        captured.header("accept").as_deref(),
        Some("text/event-stream")
    );
    assert_eq!(
        captured.header("chatgpt-account-id").as_deref(),
        Some("acct-123")
    );
    // 运行时刷新后 key 来自凭证而非静态 provider key
    assert_eq!(
        captured.header("authorization").as_deref(),
        Some("Bearer codex-access-token")
    );
    assert_eq!(
        captured.header("originator").as_deref(),
        Some("codex_cli_rs")
    );
    let ua = captured.header("user-agent").unwrap_or_default();
    assert!(
        ua.starts_with("codex_cli_rs/"),
        "UA 应为 codex CLI,实际 {ua}"
    );
}

#[tokio::test]
async fn test_responses_payload_tier_is_serialized_before_input() {
    let (server, captured) = spawn_captured_server(
        "/responses",
        StatusCode::OK,
        json!({
            "id": "resp_routing", "object": "response", "model": "gpt-5",
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "ok"}]}],
            "usage": {"input_tokens": 1, "output_tokens": 1}
        })
        .to_string(),
    )
    .await;
    let state = mock_state();
    let provider: ProviderConfig = yaml_serde::from_str(&format!(
        "name: routing-test\nprotocol: openai_responses\nbase_url: '{}'\nkey: sk-test\nproxy_url: direct\nmodels:\n  - name: gpt-5\n    alias: routing-test\n", server.url
    )).unwrap();
    {
        let mut config = state.config.write().await;
        let snapshot = Arc::make_mut(&mut config);
        snapshot.providers.push(provider);
        snapshot.payload_rules = yaml_serde::from_str(
            "- models: ['*']\n  protocol: openai_responses\n  params:\n    service_tier: priority\n"
        ).unwrap();
        PayloadRule::compile_all(&mut snapshot.payload_rules).unwrap();
    }
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "model": "routing-test", "max_tokens": 64, "stream": false,
                "messages": [{"role": "user", "content": "hi"}]
            })
            .to_string(),
        ))
        .unwrap();
    let response = app(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let raw = captured.raw_body.lock().unwrap().clone().unwrap();
    // GPT adapter 路径省略空 instructions;路由字段仍须先于 input 序列化
    assert!(
        std::str::from_utf8(&raw)
            .unwrap()
            .starts_with(r#"{"model":"gpt-5","stream":false,"service_tier":"priority""#)
    );
    assert_eq!(captured.body()["service_tier"], "priority");
}

#[tokio::test]
async fn test_codex_provider_compresses_request_body() {
    let (server, captured) = spawn_captured_sse_server(
        "/responses",
        StatusCode::OK,
        codex_sse_completed("resp_codex_zstd", "ok", 1),
    )
    .await;

    // fresh 凭证:运行时刷新直接命中,不触发网络
    let dir = tempfile::tempdir().unwrap();
    let cred = crate::codex::CodexCredential {
        r#type: "codex".to_string(),
        id_token: String::new(),
        access_token: "codex-access-token".to_string(),
        refresh_token: "codex-refresh-token".to_string(),
        account_id: "acct-123".to_string(),
        last_refresh: String::new(),
        email: "user@example.com".to_string(),
        plan_type: "pro".to_string(),
        expired: "2999-01-01T00:00:00Z".to_string(),
        disabled: false,
    };
    let cred_path = crate::codex::store::save(dir.path(), &cred).unwrap();

    let state = mock_state();
    let mut metadata = std::collections::HashMap::new();
    metadata.insert(
        "credential_path".to_string(),
        cred_path.to_string_lossy().to_string(),
    );
    metadata.insert("email".to_string(), "user@example.com".to_string());
    metadata.insert("account_id".to_string(), "acct-123".to_string());
    metadata.insert("provider_type".to_string(), "codex".to_string());
    let provider = ProviderConfig::new(
        "codex-user".to_string(),
        Protocol::OpenAiResponses,
        vec![server.url.clone()],
        "stale-key".to_string(),
        Some("direct".to_string()),
        false,
        vec![ccextra_core::route::ModelConfig {
            name: "gpt-5.6-terra".to_string(),
            alias: "codex-test".to_string(),
            max_input_tokens: None,
            max_tokens: None,
        }],
    )
    .with_metadata(metadata);
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "codex-test",
                "max_tokens": 64,
                "stream": false,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    // codex 订阅请求:声明 zstd 编码,线上字节解压后与出站 JSON 等价
    assert_eq!(captured.header("content-encoding").as_deref(), Some("zstd"));
    // 压缩 body 不影响路由提示:hint 从压缩前的最终 body 构造
    assert_eq!(
        captured.header("x-codex-routing-hint").as_deref(),
        Some("model=gpt-5.6-terra")
    );
    let raw = captured
        .raw_body
        .lock()
        .unwrap()
        .clone()
        .expect("应捕获原始请求字节");
    let decompressed = zstd::stream::decode_all(&raw[..]).unwrap();
    let body: serde_json::Value = serde_json::from_slice(&decompressed).unwrap();
    assert_eq!(body["model"], "gpt-5.6-terra");
    // Codex OAuth 非流入站强制出站 stream=true
    assert_eq!(body["stream"], true);
    // GPT 上游首条消息转 developer 适配块;解压后结构完整即证明压缩无损
    assert_eq!(body["input"][0]["role"], "developer");
}

#[tokio::test]
async fn test_static_gpt_provider_omits_account_id_header() {
    let (server, captured) = spawn_captured_server(
        "/responses",
        StatusCode::OK,
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_static",
                "model": "gpt-5.6-terra",
                "output": [{
                    "type": "message",
                    "content": [{"type": "output_text", "text": "ok"}]
                }],
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }
        })
        .to_string(),
    )
    .await;

    let state = mock_state();
    let provider: ProviderConfig = yaml_serde::from_str(&format!(
        r#"
name: static-gpt
protocol: openai_responses
base_url: "{}"
key: sk-static
proxy_url: "direct"
models:
  - name: gpt-5.6-terra
    alias: static-gpt-test
"#,
        server.url
    ))
    .unwrap();
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    let app = app(state);
    let request = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "static-gpt-test",
                "max_tokens": 64,
                "stream": false,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    // API key 静态 provider 无 codex metadata,不发订阅身份头,也不压缩
    assert!(!captured.has_header("chatgpt-account-id"));
    assert!(!captured.has_header("content-encoding"));
    // 路由提示仅 codex OAuth 订阅请求携带(对齐 CPA applyCodexRoutingHint)
    assert!(!captured.has_header("x-codex-routing-hint"));
    assert_eq!(
        captured.header("authorization").as_deref(),
        Some("Bearer sk-static")
    );
}

async fn setup_codex_oauth_state(upstream_url: String) -> (AppState, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let cred = crate::codex::CodexCredential {
        r#type: "codex".to_string(),
        id_token: String::new(),
        access_token: "codex-access-token".to_string(),
        refresh_token: "codex-refresh-token".to_string(),
        account_id: "acct-123".to_string(),
        last_refresh: String::new(),
        email: "user@example.com".to_string(),
        plan_type: "pro".to_string(),
        expired: "2999-01-01T00:00:00Z".to_string(),
        disabled: false,
    };
    let cred_path = crate::codex::store::save(dir.path(), &cred).unwrap();
    let state = mock_state();
    let mut metadata = std::collections::HashMap::new();
    metadata.insert(
        "credential_path".to_string(),
        cred_path.to_string_lossy().to_string(),
    );
    metadata.insert("provider_type".to_string(), "codex".to_string());
    let provider = ProviderConfig::new(
        "codex-user".to_string(),
        Protocol::OpenAiResponses,
        vec![upstream_url],
        "stale-key".to_string(),
        Some("direct".to_string()),
        false,
        vec![ccextra_core::route::ModelConfig {
            name: "gpt-5.6-terra".to_string(),
            alias: "codex-test".to_string(),
            max_input_tokens: None,
            max_tokens: None,
        }],
    )
    .with_metadata(metadata);
    Arc::make_mut(&mut *state.config.write().await)
        .providers
        .push(provider);
    (state, dir)
}

#[tokio::test]
async fn test_codex_non_stream_aggregates_sse_and_updates_caches() {
    let sig = "gAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let sse = format!(
        concat!(
            "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_agg\",\"model\":\"gpt-5.6-terra\"}}}}\n\n",
            "event: response.output_item.done\ndata: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"reasoning\",\"encrypted_content\":\"{sig}\"}}}}\n\n",
            "event: response.output_item.done\ndata: {{\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{{\"type\":\"message\",\"content\":[{{\"type\":\"output_text\",\"text\":\"hello from sse\"}}]}}}}\n\n",
            "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_agg\",\"model\":\"gpt-5.6-terra\",\"output\":[],\"usage\":{{\"input_tokens\":321,\"output_tokens\":9}}}}}}\n\n"
        ),
        sig = sig
    );
    let (server, captured) = spawn_captured_sse_server("/responses", StatusCode::OK, sse).await;
    let (state, _dir) = setup_codex_oauth_state(server.url.clone()).await;

    let req = Request::builder()
        .uri("/v1/messages")
        .method("POST")
        .header("content-type", "application/json")
        .header("x-claude-code-session-id", "sess-agg-1")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "codex-test",
                "max_tokens": 64,
                "stream": false,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let resp = app(state.clone()).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        captured.header("accept").as_deref(),
        Some("text/event-stream")
    );
    let raw = captured.raw_body.lock().unwrap().clone().unwrap();
    let outbound: serde_json::Value =
        serde_json::from_slice(&zstd::stream::decode_all(&raw[..]).unwrap()).unwrap();
    assert_eq!(outbound["stream"], true);

    let body_bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(v["type"], "message");
    assert_eq!(v["id"], "resp_agg");
    assert_eq!(v["content"][0]["type"], "thinking");
    assert_eq!(v["content"][0]["signature"], sig);
    assert_eq!(v["content"][1]["type"], "text");
    assert_eq!(v["content"][1]["text"], "hello from sse");
    assert_eq!(v["usage"]["input_tokens"], 321);
    assert_eq!(v["usage"]["output_tokens"], 9);

    // last_input_tokens 与 replay_cache 均被写入
    let cached_tokens = state.last_input_tokens.lock().unwrap().get("sess-agg-1");
    assert_eq!(cached_tokens, Some(321));
    let mut replay_probe = json!({"input": [{"type": "message", "role": "user", "content": "hi"}]});
    assert!(
        state
            .replay_cache
            .apply_to_body("gpt-5.6-terra:sess-agg-1", &mut replay_probe, false)
    );
}

#[tokio::test]
async fn test_codex_non_stream_sse_errors_and_truncated_eof_map_to_502() {
    let cases = [
        (
            "response.failed",
            "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"type\":\"server_error\",\"message\":\"upstream boom\"}}}\n\n",
            "upstream boom",
        ),
        (
            "stream error event",
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request\",\"code\":\"cyber_policy\",\"message\":\"policy blocked\"}}\n\n",
            "policy blocked",
        ),
        (
            "0-token empty incomplete",
            "event: response.incomplete\ndata: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"r_inc\",\"output\":[],\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
            "incomplete empty response",
        ),
        (
            "truncated EOF without terminal",
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r_eof\"}}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
            "终态前中断",
        ),
    ];

    for (name, sse, expected_substr) in cases {
        let (server, _captured) =
            spawn_captured_sse_server("/responses", StatusCode::OK, sse).await;
        let (state, _dir) = setup_codex_oauth_state(server.url.clone()).await;
        let req = Request::builder()
            .uri("/v1/messages")
            .method("POST")
            .header("content-type", "application/json")
            .header("x-claude-code-session-id", "sess-err")
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "model": "codex-test",
                    "max_tokens": 64,
                    "stream": false,
                    "messages": [{"role": "user", "content": "hi"}]
                }))
                .unwrap(),
            ))
            .unwrap();
        let resp = app(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_GATEWAY,
            "case={name} 应返回 502"
        );
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["type"], "error", "case={name} body={v}");
        let msg = v["error"]["message"].as_str().unwrap_or("");
        assert!(
            msg.contains(expected_substr),
            "case={name} expected {expected_substr:?} in {msg:?}"
        );
        assert_eq!(
            state.last_input_tokens.lock().unwrap().get("sess-err"),
            None,
            "case={name} 错误路径不得污染会话缓存"
        );
    }
}

#[tokio::test]
async fn test_openai_route_drift_detector_preserves_metadata_user_id_session() {
    let mut state = mock_state();
    let mut cfg = (*state.config.read().await).as_ref().clone();
    cfg.runtime.normalize.drift_detector = true;
    let snapshot = Arc::new(cfg);
    state.config = Arc::new(RwLock::new(Arc::clone(&snapshot)));

    // 无 x-claude-code-session-id 头，仅在入站 Anthropic body.metadata.user_id 携带 session
    let headers = HeaderMap::new();
    let session_id = "0123abcd-ef01-2345-6789-abcdef012345";
    let req1 = serde_json::to_vec(&json!({
        "model": "test-gpt",
        "max_tokens": 16,
        "system": "sys-A",
        "metadata": {"user_id": format!("user_x_session_{session_id}")},
        "tools": [{"name": "bash", "description": "run", "input_schema": {"type": "object"}}],
        "messages": [
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": "hi"}
        ]
    }))
    .unwrap();
    let req2 = serde_json::to_vec(&json!({
        "model": "test-gpt",
        "max_tokens": 16,
        "system": "sys-B",
        "metadata": {"user_id": format!("user_x_session_{session_id}")},
        "tools": [{"name": "bash", "description": "run", "input_schema": {"type": "object"}}],
        "messages": [
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": "hi"}
        ]
    }))
    .unwrap();

    // 第 1 轮：播种父级基线，无漂移故不接线 usage tap
    let p1 = prepare_message_request(&state, &headers, &req1, &snapshot, None, 0)
        .await
        .expect("prepare turn 1");
    assert!(p1.drift_usage_scope.is_none());

    // 第 2 轮：system 漂移，转换后虽已丢弃 metadata，但凭借转换前提取的 cc_session 仍能观测到父级漂移
    let p2 = prepare_message_request(&state, &headers, &req2, &snapshot, None, 0)
        .await
        .expect("prepare turn 2");
    let (_, parent) = p2
        .drift_usage_scope
        .expect("parent drift should be observed via pre-conversion cc_session");
    assert_eq!(parent, format!("claude-code:{session_id}"));
}

/// /v1/messages 剥离 Claude Code 尾部 [1m]/[1M] 后缀（对齐 sub2api e08d83476）：
/// 出站 body.model、精确 payload 规则、以及上游省略 response.model 时的 message_start.message.model 均保持剥离结果；
/// 中间位置的 [1m]、裸 [1m] 与空白+[1m] 保持 404 不误剥离。
#[tokio::test]
async fn test_messages_strips_claude_code_long_context_suffix() {
    let thin_sse = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1m\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1m\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n"
    );

    let cases = [
        (
            "lowercase",
            "gpt-6.3-astra[1m]",
            "gpt-6.3-astra",
            "gpt-6.3-astra",
            false,
        ),
        ("uppercase", "gpt-5.4[1M]", "gpt-5.4", "gpt-5.4", false),
        ("duplicated", "gpt-5.4[1M][1m]", "gpt-5.4", "gpt-5.4", false),
        (
            "mapped_alias",
            "glm-5.3[1m]",
            "glm-5.3-upstream",
            "glm-5.3",
            true,
        ),
    ];

    for (name, inbound, want_upstream, want_response, want_tier) in cases {
        let (server, captured) =
            spawn_captured_sse_server("/responses", StatusCode::OK, thin_sse).await;
        let state = mock_state();
        let provider: ProviderConfig = yaml_serde::from_str(&format!(
            r#"
name: responses-1m
protocol: openai_responses
base_url: "{}"
key: sk-test
proxy_url: "direct"
models:
  - name: gpt-6.3-astra
    alias: gpt-6.3-astra
  - name: gpt-5.4
    alias: gpt-5.4
  - name: glm-5.3-upstream
    alias: glm-5.3
"#,
            server.url
        ))
        .unwrap();
        {
            let mut cfg = state.config.write().await;
            let snapshot = Arc::make_mut(&mut cfg);
            snapshot.providers.push(provider);
            snapshot.payload_rules = yaml_serde::from_str(
                "- models: ['glm-5.3']\n  protocol: openai_responses\n  params:\n    service_tier: priority\n",
            )
            .unwrap();
            PayloadRule::compile_all(&mut snapshot.payload_rules).unwrap();
        }

        let req = Request::builder()
            .uri("/v1/messages")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "model": inbound,
                    "max_tokens": 32,
                    "stream": true,
                    "messages": [{"role": "user", "content": "hi"}]
                }))
                .unwrap(),
            ))
            .unwrap();
        let resp = app(state).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "case={name}");
        assert_eq!(
            captured.body()["model"],
            want_upstream,
            "case={name} upstream model"
        );
        if want_tier {
            assert_eq!(
                captured.body()["service_tier"],
                "priority",
                "case={name} exact payload rule should match normalized model"
            );
        }
        let body_bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let sse_text = std::str::from_utf8(&body_bytes).unwrap();
        let (_, after) = sse_text
            .split_once("event: message_start\ndata: ")
            .expect("message_start 应存在");
        let start_line = after.lines().next().unwrap();
        let start_json: Value = serde_json::from_str(start_line).unwrap();
        assert_eq!(
            start_json["message"]["model"], want_response,
            "case={name} response message.model"
        );
    }

    // 不可剥离形态:仍返回 404
    for bad in ["gpt-5.4[1m]-preview", "[1m]", " [1m]"] {
        let state = mock_state();
        let req = Request::builder()
            .uri("/v1/messages")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "model": bad,
                    "max_tokens": 32,
                    "messages": [{"role": "user", "content": "hi"}]
                }))
                .unwrap(),
            ))
            .unwrap();
        let resp = app(state).oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "bad model {bad:?} 应返回 404"
        );
    }
}

/// /v1/messages/count_tokens 同样支持剥离尾部 [1m] 后缀并按映射上游名转发。
#[tokio::test]
async fn test_count_tokens_strips_claude_code_long_context_suffix() {
    let (server, captured) = spawn_captured_server(
        "/v1/messages/count_tokens",
        StatusCode::OK,
        r#"{"input_tokens":123}"#.to_string(),
    )
    .await;
    let state = mock_state();
    Arc::make_mut(&mut *state.config.write().await).providers[0]
        .set_base_url_for_test(server.url.clone());

    let req = Request::builder()
        .uri("/v1/messages/count_tokens")
        .method("POST")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"model": "test-opus[1M][1m]", "messages": []}).to_string(),
        ))
        .unwrap();
    let resp = app(state).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(captured.body()["model"], "claude-opus-5");
    let body = to_bytes(resp.into_body(), 1024).await.unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["input_tokens"], 123);
}
