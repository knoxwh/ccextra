//! 出站 TLS 档位选择:provider 显式 `tls_profile` 优先,否则只给 Anthropic 官方端点复刻 Claude Code 指纹
//!
//! 第三方 Claude 中转走默认档位(reqwest/rustls),ALPN 可协商 h2

use axum::http::Uri;
use ccextra_core::route::{Protocol, TlsProfile};

/// 自动走 Bun 档位的官方主机;与官方透传 base_url 校验接受的主机一致
const ANTHROPIC_OFFICIAL_HOST: &str = "api.anthropic.com";

/// 选出站档位:
/// 1. `anthropic_official` 固定 Bun(配置校验已拒绝 `tls_profile: default`)
/// 2. 其余协议显式 `tls_profile` 优先
/// 3. `protocol: claude` 且 URL 指向官方主机 → Bun
/// 4. 其余(含第三方 Claude 中转)→ Default
pub(crate) fn select_tls_profile(
    protocol: Protocol,
    explicit: Option<TlsProfile>,
    url: &str,
) -> TlsProfile {
    match (protocol, explicit) {
        (Protocol::AnthropicOfficial, _) => TlsProfile::Bun,
        (_, Some(profile)) => profile,
        (Protocol::Claude, None) if is_anthropic_official_url(url) => TlsProfile::Bun,
        _ => TlsProfile::Default,
    }
}

/// https + 主机精确为 api.anthropic.com(大小写不敏感)+ 端口缺省或 443。
/// 子域、仿冒后缀、末尾点、空端口、userinfo 与非 https 一律不算
fn is_anthropic_official_url(url: &str) -> bool {
    let Ok(uri) = url.parse::<Uri>() else {
        return false;
    };
    let Some(authority) = uri.authority() else {
        return false;
    };
    uri.scheme_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("https"))
        && !authority.as_str().contains('@')
        && !authority.as_str().ends_with(':')
        && authority
            .host()
            .eq_ignore_ascii_case(ANTHROPIC_OFFICIAL_HOST)
        && matches!(authority.port_u16(), None | Some(443))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_PROTOCOLS: [Protocol; 5] = [
        Protocol::Claude,
        Protocol::OpenAiChat,
        Protocol::OpenAiResponses,
        Protocol::Gemini,
        Protocol::AnthropicOfficial,
    ];

    #[test]
    fn official_host_matches_case_insensitive_with_default_port_and_any_path() {
        for url in [
            "https://api.anthropic.com",
            "https://api.anthropic.com/",
            "https://api.anthropic.com/v1/messages?beta=true",
            "https://API.ANTHROPIC.COM",
            "HTTPS://Api.Anthropic.Com/v1",
            "https://api.anthropic.com:443",
            "https://api.anthropic.com:443/v1/messages",
        ] {
            assert!(is_anthropic_official_url(url), "{url}");
            assert_eq!(
                select_tls_profile(Protocol::Claude, None, url),
                TlsProfile::Bun,
                "{url}"
            );
        }
    }

    #[test]
    fn non_official_hosts_stay_default() {
        for url in [
            // 端口
            "https://api.anthropic.com:8443",
            "https://api.anthropic.com:80",
            "https://api.anthropic.com:",
            // 非 https
            "http://api.anthropic.com",
            "http://api.anthropic.com:443",
            "wss://api.anthropic.com",
            // 子域与上级域
            "https://eu.api.anthropic.com",
            "https://xapi.anthropic.com",
            "https://anthropic.com",
            "https://console.anthropic.com",
            // 仿冒
            "https://api.anthropic.com.evil.example",
            "https://api-anthropic.com",
            "https://api.anthropic.co",
            "https://api.anthropic.com./v1",
            "https://api.anthropic.com@evil.example",
            "https://user@api.anthropic.com",
            "https://evil.example/api.anthropic.com",
            "https://evil.example/?u=https://api.anthropic.com",
            // 第三方中转与无效输入
            "https://mg-new.evolai.cn/claude-proxy",
            "http://127.0.0.1:8080",
            "api.anthropic.com",
            "",
            "not a url",
        ] {
            assert!(!is_anthropic_official_url(url), "{url}");
            assert_eq!(
                select_tls_profile(Protocol::Claude, None, url),
                TlsProfile::Default,
                "{url}"
            );
        }
    }

    #[test]
    fn official_protocol_is_always_bun() {
        for explicit in [None, Some(TlsProfile::Bun), Some(TlsProfile::Default)] {
            for url in ["https://api.anthropic.com", "http://127.0.0.1:1"] {
                assert_eq!(
                    select_tls_profile(Protocol::AnthropicOfficial, explicit, url),
                    TlsProfile::Bun
                );
            }
        }
    }

    #[test]
    fn explicit_profile_wins_for_non_official_protocols() {
        for protocol in ALL_PROTOCOLS
            .into_iter()
            .filter(|p| *p != Protocol::AnthropicOfficial)
        {
            for url in ["https://api.anthropic.com", "https://relay.example/claude"] {
                for profile in [TlsProfile::Bun, TlsProfile::Default] {
                    assert_eq!(
                        select_tls_profile(protocol, Some(profile), url),
                        profile,
                        "{protocol:?} {url}"
                    );
                }
            }
        }
    }

    #[test]
    fn only_claude_protocol_auto_selects_bun_on_official_host() {
        for protocol in ALL_PROTOCOLS {
            let expected = match protocol {
                Protocol::Claude | Protocol::AnthropicOfficial => TlsProfile::Bun,
                _ => TlsProfile::Default,
            };
            assert_eq!(
                select_tls_profile(protocol, None, "https://api.anthropic.com/v1"),
                expected,
                "{protocol:?}"
            );
        }
    }
}
