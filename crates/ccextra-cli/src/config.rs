// 配置文件加载与解析

use anyhow::Result;
use ccextra_core::route::ProviderConfig;
use ccextra_core::secret::looks_like_bcrypt;
use ccextra_server::http::{LoggingConfig, NormalizeConfig, PayloadRule};
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::fs;

#[derive(Debug, Deserialize)]
pub struct Config {
    pub server: ServerConfig,
    pub providers: Vec<ProviderConfig>,
    pub payload: Option<Vec<PayloadRule>>,
    pub normalize: NormalizeConfig,
    pub logging: LoggingConfig,
    /// 入口 secret key(可选);配置后 /v1/messages(含 count_tokens)与 /v1/models 需 x-api-key 或 Bearer 匹配
    #[serde(default)]
    pub secret_key: Option<String>,
    /// xAI 凭证目录(可选);默认配置文件旁 `.cache/xai`
    #[serde(default)]
    pub xai_auth_dir: Option<String>,
    /// Codex 凭证目录(可选);默认配置文件旁 `.cache/codex`
    #[serde(default)]
    pub codex_auth_dir: Option<String>,
    /// User-Agent 覆盖(可选);缺失时用默认值
    #[serde(default)]
    pub user_agents: Option<UserAgents>,
    /// reasoning 级别注册表路径(可选);相对配置文件解析,默认同目录 `models.json`
    #[serde(default)]
    pub models_file: Option<String>,
    /// 官方订阅透传独立实例(8223)开关:on/off(也接受 bool),缺省 off。
    /// 仅 service.sh 读取以决定是否管理该实例;不改变本进程任何行为,/reload 不生效
    #[serde(default, deserialize_with = "de_on_off")]
    pub official_instance: bool,
    /// 已移除的 Antigravity 配置项:只为识别旧配置并告警,内容忽略
    #[serde(default, rename = "auth_dir")]
    removed_auth_dir: Option<IgnoredAny>,
    #[serde(default, rename = "antigravity")]
    removed_antigravity: Option<IgnoredAny>,
    #[serde(default, rename = "antigravity_models")]
    removed_antigravity_models: Option<IgnoredAny>,
}

/// `official_instance` 取值:`on`/`off` 或 bool;其他值(含空值)报错
fn de_on_off<'de, D>(d: D) -> std::result::Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OnOff;
    impl serde::de::Visitor<'_> for OnOff {
        type Value = bool;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("on 或 off(也接受 true/false)")
        }
        fn visit_bool<E: serde::de::Error>(self, v: bool) -> std::result::Result<bool, E> {
            Ok(v)
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<bool, E> {
            match v {
                "on" => Ok(true),
                "off" => Ok(false),
                _ => Err(E::invalid_value(serde::de::Unexpected::Str(v), &self)),
            }
        }
    }
    d.deserialize_any(OnOff)
}

#[derive(Debug, Deserialize, Clone)]
pub struct UserAgents {
    /// Claude CLI UA,默认 "claude-cli/2.1.319"
    pub claude_cli: Option<String>,
    /// Codex CLI UA,默认 "codex_cli_rs/0.153.3 (Mac OS 26.6.2; arm64)"
    pub codex_tui: Option<String>,
    /// Grok CLI 版本号,默认 "1.0.46"(完整交互式 UA 运行时拼接 os/arch)
    pub grok_version: Option<String>,
    /// 已移除的 Antigravity UA:只为识别旧配置并告警,内容忽略
    #[serde(default, rename = "antigravity")]
    removed_antigravity: Option<IgnoredAny>,
}

#[derive(Debug, Deserialize)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    /// 全局代理兜底;provider 未配置代理或存在 OAuth 凭证时必填。`direct`/`none` = 直连,缺失/空值/非法见 `ccextra_core::proxy`
    #[serde(default)]
    pub proxy_url: Option<String>,
}

impl Config {
    /// 旧配置里残留的 Antigravity 配置项(已移除、被忽略);调用方负责告警
    pub fn removed_antigravity_keys(&self) -> Vec<&'static str> {
        [
            (self.removed_auth_dir.is_some(), "auth_dir"),
            (self.removed_antigravity.is_some(), "antigravity"),
            (
                self.removed_antigravity_models.is_some(),
                "antigravity_models",
            ),
            (
                self.user_agents
                    .as_ref()
                    .is_some_and(|ua| ua.removed_antigravity.is_some()),
                "user_agents.antigravity",
            ),
        ]
        .into_iter()
        .filter_map(|(present, key)| present.then_some(key))
        .collect()
    }

    pub fn load(path: &str) -> Result<Self> {
        let content = fs::read_to_string(path)?;
        let mut config: Config = yaml_serde::from_str(&content)?;

        // secret_key 明文自动转 bcrypt,并回写配置文件(下次启动识别哈希不重复转)
        if let Some(secret) = &config.secret_key
            && !secret.is_empty()
            && !looks_like_bcrypt(secret)
        {
            if secret.starts_with("sk-ant-") {
                anyhow::bail!(
                    "secret_key 不得以 sk-ant- 开头(该前缀保留给 Anthropic 凭证,会被认证层直接拒绝)"
                );
            }
            let hashed = bcrypt::hash(secret, bcrypt::DEFAULT_COST)?;
            config.secret_key = Some(hashed.clone());
            persist_secret(path, &content, &hashed)?;
        }
        if let Some(ref mut rules) = config.payload {
            PayloadRule::compile_all(rules)
                .map_err(|e| anyhow::anyhow!("payload 规则编译失败: {e}"))?;
        }
        Ok(config)
    }
}

/// 回写 secret_key 哈希到配置文件(保留其余内容与缩进;保留行尾注释)
fn persist_secret(path: &str, content: &str, hashed: &str) -> Result<()> {
    let mut out = String::with_capacity(content.len() + 16);
    for line in content.lines() {
        // 用字符索引找首个非空白字节偏移,避免非 ASCII 空白时字节切片 panic
        let indent_len = line
            .char_indices()
            .find(|(_, c)| !c.is_whitespace())
            .map_or(line.len(), |(i, _)| i);
        if line[indent_len..].starts_with("secret_key:") {
            let indent = &line[..indent_len];
            let comment = find_trailing_comment(&line[indent_len..]);
            match comment {
                Some(c) => out.push_str(&format!("{indent}secret_key: \"{hashed}\" {c}\n")),
                None => out.push_str(&format!("{indent}secret_key: \"{hashed}\"\n")),
            }
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    // 原子写:临时文件 + rename,写到一半崩溃不留半截配置(对齐凭证文件)
    let tmp = format!("{path}.{}.tmp", std::process::id());
    let result = (|| -> Result<()> {
        use std::io::Write;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        // 创建即限权:临时文件含全部 provider key,不得宽于原文件;无原文件默认 0600
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mode = fs::metadata(path).map_or(0o600, |m| m.permissions().mode() & 0o777);
            options.mode(mode);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(out.as_bytes())?;
        // rename 前落盘,断电不留空文件(对齐 write_atomic)
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// 提取行尾注释(引号外的 `#` 之后),保留重写行时不会丢注释
fn find_trailing_comment(line: &str) -> Option<&str> {
    let mut in_quotes = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => {
                let comment = line[i..].trim();
                return if comment.is_empty() {
                    None
                } else {
                    Some(comment)
                };
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_load_valid_config() {
        let yaml = r#"
server:
  host: "127.0.0.1"
  port: 8222

providers:
  - name: test-provider
    protocol: claude
    base_url: https://example.com
    key: sk-test
    models:
      - name: claude-opus-5
        alias: test-opus

normalize:
  enabled: true
  drift_detector: false

logging:
  level: info
  request_body: false
"#;
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(yaml.as_bytes()).unwrap();
        let config = Config::load(file.path().to_str().unwrap()).unwrap();
        assert_eq!(config.server.host, "127.0.0.1");
        assert_eq!(config.server.port, 8222);
        assert_eq!(config.providers.len(), 1);
        assert_eq!(config.providers[0].name, "test-provider");
    }

    #[test]
    fn test_load_with_proxy_url() {
        let yaml = r#"
server:
  host: "0.0.0.0"
  port: 8080
  proxy_url: "http://proxy:7890"

providers:
  - name: test
    protocol: openai_chat
    base_url: https://api.openai.com
    key: sk-xxx
    proxy_url: "direct"
    models:
      - name: gpt-4
        alias: gpt4

normalize:
  enabled: false
  drift_detector: false

logging:
  level: debug
  request_body: true
"#;
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(yaml.as_bytes()).unwrap();
        let config = Config::load(file.path().to_str().unwrap()).unwrap();
        assert_eq!(config.server.proxy_url, Some("http://proxy:7890".into()));
        assert_eq!(config.providers[0].proxy_url, Some("direct".into()));
        assert!(config.logging.request_body);
    }

    #[test]
    fn test_load_with_payload_rules() {
        let yaml = r#"
server:
  host: "127.0.0.1"
  port: 8222

providers:
  - name: test
    protocol: claude
    base_url: https://example.com
    key: sk-test
    models:
      - name: model-1
        alias: m1

payload:
  - models:
      - "*glm*"
      - "*kimi*"
    params:
      max_tokens: 32000
      temperature: 0.1

normalize:
  enabled: true
  drift_detector: true

logging:
  level: info
  request_body: false
"#;
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(yaml.as_bytes()).unwrap();
        let config = Config::load(file.path().to_str().unwrap()).unwrap();
        assert!(config.payload.is_some());
        let rules = config.payload.unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].models.len(), 2);
        assert_eq!(
            rules[0].params.get("max_tokens").unwrap(),
            &serde_json::json!(32000)
        );
    }

    #[test]
    fn test_load_prompt_cache_key_flag() {
        // provider 级 prompt_cache_key 开关:缺省 false,显式 true 生效
        let yaml = r#"
server:
  host: "127.0.0.1"
  port: 8222

providers:
  - name: with-flag
    protocol: openai_responses
    base_url: https://example.com
    key: sk-test
    prompt_cache_key: true
    models:
      - name: m1
        alias: a1
  - name: without-flag
    protocol: openai_chat
    base_url: https://example.com
    key: sk-test
    models:
      - name: m2
        alias: a2

normalize:
  enabled: true
  drift_detector: false

logging:
  level: info
  request_body: false
"#;
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(yaml.as_bytes()).unwrap();
        let config = Config::load(file.path().to_str().unwrap()).unwrap();
        assert!(config.providers[0].prompt_cache_key);
        assert!(!config.providers[1].prompt_cache_key);
        assert!(config.models_file.is_none());
    }

    #[test]
    fn test_load_models_file() {
        let yaml = r#"
server:
  host: "127.0.0.1"
  port: 8222

providers:
  - name: test
    protocol: claude
    base_url: https://example.com
    key: sk-test
    models:
      - name: m1
        alias: a1

normalize:
  enabled: true
  drift_detector: false

logging:
  level: info
  request_body: false

models_file: "custom-models.json"
"#;
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(yaml.as_bytes()).unwrap();
        let config = Config::load(file.path().to_str().unwrap()).unwrap();
        assert_eq!(config.models_file.as_deref(), Some("custom-models.json"));
        assert!(config.removed_antigravity_keys().is_empty());
    }

    /// 旧配置残留的 Antigravity 项仍可加载(内容忽略),并被识别出来供告警
    #[test]
    fn test_load_reports_removed_antigravity_keys() {
        let yaml = r#"
server:
  host: "127.0.0.1"
  port: 8222
providers: []
normalize:
  enabled: true
  drift_detector: false
logging:
  level: info
  request_body: false
auth_dir: ".cache/antigravity"
antigravity:
  connection-pool:
    enabled: true
antigravity_models:
  - "gemini-*"
user_agents:
  claude_cli: "claude-cli/2.1.319"
  antigravity: "antigravity/hub/2.10.0 darwin/arm64"
"#;
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(yaml.as_bytes()).unwrap();
        let config = Config::load(file.path().to_str().unwrap()).unwrap();
        assert_eq!(
            config.removed_antigravity_keys(),
            vec![
                "auth_dir",
                "antigravity",
                "antigravity_models",
                "user_agents.antigravity"
            ]
        );
    }

    /// 旧的 antigravity 协议 provider 直接报错(协议已不存在),不静默丢路由
    #[test]
    fn test_load_rejects_antigravity_protocol_provider() {
        let yaml = r#"
server:
  host: "127.0.0.1"
  port: 8222
providers:
  - name: legacy
    protocol: antigravity
    base_url: https://example.com
    key: k
    models:
      - name: m1
        alias: a1
normalize:
  enabled: true
  drift_detector: false
logging:
  level: info
  request_body: false
"#;
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(yaml.as_bytes()).unwrap();
        let err = Config::load(file.path().to_str().unwrap()).unwrap_err();
        assert!(err.to_string().contains("antigravity"), "{err}");
    }

    #[test]
    fn test_load_missing_file() {
        let result = Config::load("/nonexistent/config.yaml");
        assert!(result.is_err());
    }

    #[test]
    fn test_load_invalid_yaml() {
        let yaml = "this is not valid: yaml: content:";
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(yaml.as_bytes()).unwrap();
        let result = Config::load(file.path().to_str().unwrap());
        assert!(result.is_err());
    }

    #[test]
    fn test_secret_key_plaintext_hashed_and_persisted() {
        let yaml = r#"
server:
  host: "127.0.0.1"
  port: 8222

secret_key: "sk-plain-123" # 入口 key,重启自动转哈希

providers: []

normalize:
  enabled: true
  drift_detector: false

logging:
  level: info
  request_body: false
"#;
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(yaml.as_bytes()).unwrap();
        let path = file.path().to_str().unwrap().to_string();

        let config = Config::load(&path).unwrap();
        let hashed = config.secret_key.unwrap();
        assert!(looks_like_bcrypt(&hashed), "应转为 bcrypt 哈希");
        assert!(bcrypt::verify("sk-plain-123", &hashed).unwrap());

        // 回写后配置文件应为哈希,二次加载不再重复哈希;行尾注释保留
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("$2a$") || content.contains("$2b$") || content.contains("$2y$"));
        assert!(!content.contains("sk-plain-123"));
        assert!(content.contains("# 入口 key,重启自动转哈希"));
    }

    #[test]
    fn test_persist_secret_unicode_whitespace_indent() {
        // 全角空格缩进(非 ASCII 空白):字符索引切片不应 panic,且正确重写
        let yaml = "　secret_key: \"sk-u\"\n";
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(yaml.as_bytes()).unwrap();
        let path = file.path().to_str().unwrap().to_string();
        persist_secret(&path, yaml, "$2b$12$abc").unwrap();
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("secret_key: \"$2b$12$abc\""));
        assert!(!content.contains("sk-u"));
    }

    /// 原子写:成功保留权限且无临时文件残留;失败清理临时文件
    #[test]
    fn test_persist_secret_atomic_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let yaml = "secret_key: \"sk-a\"\n";
        fs::write(&path, yaml).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let path_str = path.to_str().unwrap().to_string();
        persist_secret(&path_str, yaml, "$2b$12$abc").unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("$2b$12$abc"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let tmp_leftovers = || {
            fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|x| x == "tmp"))
                .count()
        };
        assert_eq!(tmp_leftovers(), 0);

        // 失败路径:目标是目录 → rename 失败,临时文件被清理
        let dir_target = dir.path().join("subdir");
        fs::create_dir(&dir_target).unwrap();
        let bad = dir_target.to_str().unwrap().to_string();
        assert!(persist_secret(&bad, yaml, "$2b$12$abc").is_err());
        assert_eq!(tmp_leftovers(), 0);

        // 无原文件:新建默认 0600,不暴露 key
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let fresh = dir.path().join("fresh.yaml");
            let fresh_str = fresh.to_str().unwrap().to_string();
            persist_secret(&fresh_str, yaml, "$2b$12$abc").unwrap();
            assert_eq!(
                fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn test_secret_key_already_bcrypt_not_rehashed() {
        let hash = bcrypt::hash("sk-already", bcrypt::DEFAULT_COST).unwrap();
        let yaml = format!(
            r#"
server:
  host: "127.0.0.1"
  port: 8222

secret_key: "{hash}"

providers: []

normalize:
  enabled: true
  drift_detector: false

logging:
  level: info
  request_body: false
"#
        );
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(yaml.as_bytes()).unwrap();
        let config = Config::load(file.path().to_str().unwrap()).unwrap();
        assert_eq!(config.secret_key.unwrap(), hash);
    }

    #[test]
    fn test_load_missing_required_field() {
        let yaml = r#"
server:
  host: "127.0.0.1"
  port: 8222

providers: []

normalize:
  enabled: true
  drift_detector: false
"#;
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(yaml.as_bytes()).unwrap();
        // 缺少 logging 字段,应解析失败
        let result = Config::load(file.path().to_str().unwrap());
        assert!(result.is_err());
    }

    #[test]
    fn test_load_rejects_invalid_payload_glob() {
        // aa4a4e7: 非法 glob 在 Config::load 失败，不静默忽略
        let yaml = r#"
server:
  host: "127.0.0.1"
  port: 8222

providers:
  - name: test
    protocol: claude
    base_url: https://example.com
    key: sk-test
    models:
      - name: model-1
        alias: m1

payload:
  - models:
      - "["
    params:
      max_tokens: 1

normalize:
  enabled: true
  drift_detector: false

logging:
  level: info
  request_body: false
"#;
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(yaml.as_bytes()).unwrap();
        let err = Config::load(file.path().to_str().unwrap()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("payload 规则编译失败"),
            "unexpected error: {msg}"
        );
        assert!(
            msg.contains("无效 payload 模型模式"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn test_official_standalone_minimal_config_loads_and_requires_normalize_and_logging() {
        let yaml = r#"
server:
  host: "127.0.0.1"
  port: 8223
  proxy_url: "direct"
normalize:
  enabled: false
  drift_detector: false
logging:
  level: info
  request_body: false
providers:
  - name: anthropic-official
    protocol: anthropic_official
    base_url: https://api.anthropic.com
    models:
      - name: claude-opus-5-5
        alias: claude-opus-5-5
      - name: "claude-*"
        alias: "claude-*"
"#;
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(yaml.as_bytes()).unwrap();
        let cfg = Config::load(file.path().to_str().unwrap()).unwrap();
        assert!(cfg.secret_key.is_none());
        assert_eq!(cfg.providers.len(), 1);
        assert!(cfg.providers[0].key.is_empty());
        ccextra_core::route::validate_providers(&cfg.providers).unwrap();

        // 缺少 normalize 仍解析失败
        let no_normalize = r#"
server:
  host: "127.0.0.1"
  port: 8223
logging:
  level: info
  request_body: false
providers: []
"#;
        let mut f2 = NamedTempFile::new().unwrap();
        f2.write_all(no_normalize.as_bytes()).unwrap();
        assert!(Config::load(f2.path().to_str().unwrap()).is_err());
    }

    #[test]
    fn test_secret_key_rejects_sk_ant_prefix_plaintext() {
        let yaml = r#"
server:
  host: "127.0.0.1"
  port: 8222
secret_key: "sk-ant-oat01-forbidden"
providers: []
normalize:
  enabled: false
  drift_detector: false
logging:
  level: info
  request_body: false
"#;
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(yaml.as_bytes()).unwrap();
        let err = Config::load(file.path().to_str().unwrap()).unwrap_err();
        assert!(
            err.to_string().contains("sk-ant-"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_official_instance_switch() {
        let base = r#"
server:
  host: "127.0.0.1"
  port: 8222
providers: []
normalize:
  enabled: false
  drift_detector: false
logging:
  level: info
  request_body: false
"#;
        let load = |extra: &str| {
            let mut file = NamedTempFile::new().unwrap();
            file.write_all(format!("{base}{extra}").as_bytes()).unwrap();
            Config::load(file.path().to_str().unwrap())
        };
        assert!(!load("").unwrap().official_instance, "缺省应为 off");
        assert!(load("official_instance: on\n").unwrap().official_instance);
        assert!(!load("official_instance: off\n").unwrap().official_instance);
        assert!(
            !load("official_instance: off  # 注释\n")
                .unwrap()
                .official_instance
        );
        assert!(
            load("official_instance: \"on\"\n")
                .unwrap()
                .official_instance
        );
        assert!(load("official_instance: true\n").unwrap().official_instance);
        assert!(
            !load("official_instance: false\n")
                .unwrap()
                .official_instance
        );
        for bad in ["yes", "ON", "1", "\"\"", ""] {
            let err = load(&format!("official_instance: {bad}\n")).unwrap_err();
            assert!(
                err.to_string().contains("on 或 off"),
                "{bad:?} 应报错: {err}"
            );
        }
    }
}
