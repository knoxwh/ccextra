use anyhow::{Context, Result};
use ccextra_core::cache_stabilization::drift_detector::DriftState;
use ccextra_core::route::ProviderConfig;
use ccextra_server::codex::{
    CodexLoginOptions, list as list_codex, resolve_auth_dir as resolve_codex_auth_dir,
    run_login as run_codex_login,
};
use ccextra_server::http::{
    AppState, ConfigSnapshot, OAuthProxyConfig, ReloadData, RuntimeConfig, UserAgentSet,
};
use ccextra_server::serve;
use ccextra_server::upstream::UpstreamClient;
use ccextra_server::xai::{
    XAILoginOptions, constants::REFRESH_SKEW_SECS as XAI_REFRESH_SKEW_SECS, list as list_xai,
    resolve_auth_dir as resolve_xai_auth_dir, run_login as run_xai_login,
};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;
use time::UtcOffset;
use tokio::sync::RwLock;
use tracing_subscriber::{
    EnvFilter, fmt::time::OffsetTime, layer::SubscriberExt, util::SubscriberInitExt,
};

mod config;
mod config_watch;

use config::Config;

#[derive(Parser)]
#[command(name = "ccextra")]
#[command(about = "Claude Code 请求代理:协议转换 + 缓存优化 + 上游路由")]
struct Cli {
    /// 配置文件路径
    #[arg(short, long, default_value = "config.yaml", global = true)]
    config: String,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// xAI Grok 设备码授权登录并写入凭证
    #[command(name = "xai-login")]
    XaiLogin {
        /// 凭证目录,默认配置文件旁 .cache/xai
        #[arg(long)]
        auth_dir: Option<String>,
        /// 不自动打开浏览器,只打印 URL
        #[arg(long)]
        no_browser: bool,
    },
    /// 列出已保存的 xAI Grok 凭证(不打印 token)
    #[command(name = "xai-status")]
    XaiStatus {
        /// 凭证目录,默认配置文件旁 .cache/xai
        #[arg(long)]
        auth_dir: Option<String>,
    },
    /// 浏览器 PKCE 登录 Codex (OpenAI ChatGPT 订阅) 并写入凭证
    #[command(name = "codex-login")]
    CodexLogin {
        /// 凭证目录,默认配置文件旁 .cache/codex
        #[arg(long)]
        auth_dir: Option<String>,
        /// 不自动打开浏览器,只打印 URL
        #[arg(long)]
        no_browser: bool,
        /// 本地回调端口,默认 1455
        #[arg(long)]
        callback_port: Option<u16>,
    },
    /// 列出已保存的 Codex 凭证(不打印 token)
    #[command(name = "codex-status")]
    CodexStatus {
        /// 凭证目录,默认配置文件旁 .cache/codex
        #[arg(long)]
        auth_dir: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Commands::XaiLogin {
            auth_dir,
            no_browser,
        }) => {
            return cmd_xai_login(&cli.config, auth_dir, no_browser).await;
        }
        Some(Commands::XaiStatus { auth_dir }) => {
            return cmd_xai_status(&cli.config, auth_dir);
        }
        Some(Commands::CodexLogin {
            auth_dir,
            no_browser,
            callback_port,
        }) => {
            return cmd_codex_login(&cli.config, auth_dir, no_browser, callback_port).await;
        }
        Some(Commands::CodexStatus { auth_dir }) => {
            return cmd_codex_status(&cli.config, auth_dir);
        }
        None => {}
    }

    // 加载配置(日志级别依赖配置,故先加载)
    let config = Config::load(&cli.config)?;

    // 初始化日志:config.logging.level 为默认,RUST_LOG 可覆盖
    // 本地时区时间戳 + 无 ANSI + 无 target,适合日志文件
    let timer_fmt = time::format_description::parse_borrowed::<2>(
        "[year]-[month]-[day] [hour]:[minute]:[second]",
    )
    .expect("valid log timestamp format");
    let timer = OffsetTime::new(
        UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC),
        timer_fmt,
    );
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::builder().parse_lossy(&config.logging.level));
    tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .compact()
                .with_ansi(false)
                .with_target(false)
                .with_thread_ids(false)
                .with_thread_names(false)
                .with_timer(timer),
        )
        .init();

    tracing::info!("配置加载成功: {} providers", config.providers.len());
    warn_removed_antigravity_keys(&config);

    let oauth_proxy = oauth_proxy_config(&cli.config, &config);
    // OAuth 凭证沿用全局代理:加载前静态校验,缺失/非法即启动失败(与 /reload 一致)
    oauth_proxy.validate_oauth_proxy()?;

    // 动态加载 xAI providers
    let xai_auth_dir = pin_auth_dir(
        &cli.config,
        config.xai_auth_dir.as_deref(),
        resolve_xai_auth_dir,
    );
    let xai_providers =
        ccextra_server::xai::load_xai_providers(&xai_auth_dir, config.server.proxy_url.as_deref())
            .await;
    if !xai_providers.is_empty() {
        tracing::info!("动态加载 {} 个 xAI providers", xai_providers.len());
    }

    // 动态加载 Codex providers
    let codex_auth_dir = pin_auth_dir(
        &cli.config,
        config.codex_auth_dir.as_deref(),
        resolve_codex_auth_dir,
    );
    let codex_providers = ccextra_server::codex::load_codex_providers(
        &codex_auth_dir,
        config.server.proxy_url.as_deref(),
    )
    .await;
    if !codex_providers.is_empty() {
        tracing::info!("动态加载 {} 个 Codex providers", codex_providers.len());
    }

    // 静态配置自身先硬校验:跨 provider alias 冲突属用户配置错误,启动即失败
    ccextra_core::route::validate_providers(&config.providers)?;
    ccextra_core::route::validate_provider_proxies(
        &config.providers,
        config.server.proxy_url.as_deref(),
    )?;

    // 合并配置与动态 OAuth providers
    let all_providers =
        merge_all_providers(config.providers.clone(), xai_providers, codex_providers);

    // 合并后复查:merge_providers 已按 alias 去重,这里只兜底告警,
    // 不让动态 OAuth provider 决定服务能否启动
    if let Err(e) = ccextra_core::route::validate_providers(&all_providers) {
        tracing::warn!("合并后 provider 校验未通过(继续启动): {e}");
    }
    tracing::info!("配置验证通过");

    // 构建应用状态
    let config_path = cli.config.clone();
    let last_official_instance =
        Arc::new(std::sync::atomic::AtomicBool::new(config.official_instance));
    let reload = Arc::new(move || -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<ReloadData>> + Send>> {
        let config_path = config_path.clone();
        let last_official_instance = Arc::clone(&last_official_instance);
        Box::pin(async move {
            let cfg = Config::load(&config_path)?;
            warn_removed_antigravity_keys(&cfg);
            let prev = last_official_instance.swap(
                cfg.official_instance,
                std::sync::atomic::Ordering::Relaxed,
            );
            if cfg.official_instance != prev {
                tracing::info!(
                    "official_instance 已改为 {}:本进程不受影响,执行 ./service.sh start(不中断 8222)或 ./service.sh restart 生效",
                    if cfg.official_instance { "on" } else { "off" }
                );
            }
            let oauth_proxy = oauth_proxy_config(&config_path, &cfg);

            // 重载时重新解析凭证目录并加载动态 providers
            let xai_auth_dir = pin_auth_dir(&config_path, cfg.xai_auth_dir.as_deref(), resolve_xai_auth_dir);
            let xai_providers = ccextra_server::xai::load_xai_providers(
                &xai_auth_dir,
                cfg.server.proxy_url.as_deref(),
            )
            .await;

            let codex_auth_dir = pin_auth_dir(&config_path, cfg.codex_auth_dir.as_deref(), resolve_codex_auth_dir);
            let codex_providers = ccextra_server::codex::load_codex_providers(
                &codex_auth_dir,
                cfg.server.proxy_url.as_deref(),
            )
            .await;
            let providers = merge_all_providers(cfg.providers, xai_providers, codex_providers);

            let user_agents = build_user_agents(cfg.user_agents.as_ref());
            let thinking_registry = load_thinking_registry(&config_path, cfg.models_file.as_deref())?;

            Ok(ReloadData {
                providers,
                payload_rules: cfg.payload.unwrap_or_default(),
                normalize: cfg.normalize,
                logging: with_pinned_log_dir(cfg.logging, &config_path),
                secret: cfg.secret_key,
                proxy_url: cfg.server.proxy_url,
                user_agents,
                thinking_registry,
                oauth_proxy,
            })
        })
    });

    let user_agents = build_user_agents(config.user_agents.as_ref());
    let models_watch_path = pin_path(
        &cli.config,
        config.models_file.as_deref().unwrap_or("models.json"),
    );
    let thinking_registry = load_thinking_registry(&cli.config, config.models_file.as_deref())?;

    let runtime = RuntimeConfig {
        normalize: config.normalize,
        logging: with_pinned_log_dir(config.logging, &cli.config),
        secret: config.secret_key,
        upstream: UpstreamClient::new(config.server.proxy_url),
        user_agents,
        thinking_registry,
    };
    let payload_rules = config.payload.unwrap_or_default();
    let config_snapshot = Arc::new(ConfigSnapshot {
        version: 1,
        providers: all_providers,
        payload_rules,
        runtime,
    });

    let state = AppState {
        config: Arc::new(RwLock::new(config_snapshot)),
        reload_lock: Arc::new(tokio::sync::Mutex::new(())),
        reload,
        drift: DriftState::new(1000),
        replay_cache: ccextra_server::sse::replay_cache::ReplayCache::new(
            std::time::Duration::from_secs(3600),
            1024,
        ),
        kimi_thinking_replay_cache:
            ccextra_server::sse::kimi_thinking_replay_cache::KimiThinkingReplayCache::new(
                std::time::Duration::from_secs(3600),
                1024,
            ),
        last_input_tokens: Arc::new(std::sync::Mutex::new(
            ccextra_server::http::session_tokens::SessionTokenCache::new(),
        )),
    };

    // 保存 config / models.json → 热重载（对齐 CPA；保留 POST /reload）
    config_watch::spawn_config_watcher(
        state.clone(),
        PathBuf::from(&cli.config),
        models_watch_path,
    );

    // 启动 HTTP 服务
    let addr = format!("{}:{}", config.server.host, config.server.port);
    tracing::info!("ccextra 启动中...");

    serve(&addr, state).await?;

    Ok(())
}

/// 旧配置残留的 Antigravity 项:已忽略,告警提示清理(不硬失败,避免热重载因残留项回滚)
fn warn_removed_antigravity_keys(config: &Config) {
    for key in config.removed_antigravity_keys() {
        tracing::warn!("配置项 {key} 已随 Antigravity 支持移除,已忽略;请从配置文件删除");
    }
}

fn load_optional_config(path: &str) -> Option<Config> {
    Config::load(path).ok()
}

/// 登录命令必须读到配置:代理取 `server.proxy_url`(缺失/非法即报错,见 `ccextra_core::proxy`)。
/// 读取失败直接报出原因,不当作「未配置代理」。
fn load_login_config(path: &str) -> Result<Config> {
    Config::load(path).with_context(|| format!("登录需读取配置 {path} 中的 server.proxy_url"))
}

fn xai_auth_dir_from(config_path: &str, override_dir: Option<String>) -> PathBuf {
    let raw = if let Some(dir) = override_dir {
        Some(dir)
    } else {
        load_optional_config(config_path).and_then(|cfg| cfg.xai_auth_dir)
    };
    pin_auth_dir(config_path, raw.as_deref(), resolve_xai_auth_dir)
}

fn codex_auth_dir_from(config_path: &str, override_dir: Option<String>) -> PathBuf {
    let raw = if let Some(dir) = override_dir {
        Some(dir)
    } else {
        load_optional_config(config_path).and_then(|cfg| cfg.codex_auth_dir)
    };
    pin_auth_dir(config_path, raw.as_deref(), resolve_codex_auth_dir)
}

/// 读用户 models.json。缺文件 = 空表不钳;解析失败则启动/reload 报错。
fn load_thinking_registry(
    config_path: &str,
    models_file: Option<&str>,
) -> anyhow::Result<Arc<Vec<ccextra_core::thinking::ModelCapability>>> {
    let path = pin_path(config_path, models_file.unwrap_or("models.json"));
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let models = ccextra_core::thinking::parse_registry(&text).map_err(|e| {
                anyhow::anyhow!("解析 reasoning 注册表失败 {}: {e}", path.display())
            })?;
            tracing::info!(
                "加载 reasoning 注册表 {} 条: {}",
                models.len(),
                path.display()
            );
            Ok(Arc::new(models))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::info!("未找到 reasoning 注册表 {}, 不钳制 effort", path.display());
            Ok(Arc::new(Vec::new()))
        }
        Err(e) => Err(anyhow::anyhow!(
            "读取 reasoning 注册表失败 {}: {e}",
            path.display()
        )),
    }
}

/// 相对路径钉在配置文件所在目录,不跟进程 cwd 走
fn pin_path(config_path: &str, raw: &str) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        return path;
    }
    let parent = PathBuf::from(config_path);
    match parent.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(dir) => dir.join(path),
        None => path,
    }
}

/// 把 request_body 落盘目录钉到配置文件旁 `logs`(不新增 YAML 字段)
fn with_pinned_log_dir(
    mut logging: ccextra_server::http::LoggingConfig,
    config_path: &str,
) -> ccextra_server::http::LoggingConfig {
    logging.log_dir = Some(pin_path(config_path, "logs"));
    logging
}

/// 相对路径钉在配置文件所在目录,不跟进程 cwd 走
fn pin_auth_dir<F>(config_path: &str, raw: Option<&str>, resolver: F) -> PathBuf
where
    F: FnOnce(Option<&str>) -> PathBuf,
{
    let path = resolver(raw);
    if path.is_absolute() {
        return path;
    }
    let parent = PathBuf::from(config_path);
    let base = parent.parent().filter(|p| !p.as_os_str().is_empty());
    match base {
        Some(dir) => dir.join(path),
        None => path,
    }
}

/// OAuth 凭证目录与全局代理(代理静态校验用),相对目录始终相对配置文件解析。
fn oauth_proxy_config(config_path: &str, config: &Config) -> OAuthProxyConfig {
    OAuthProxyConfig {
        xai_auth_dir: Some(pin_auth_dir(
            config_path,
            config.xai_auth_dir.as_deref(),
            resolve_xai_auth_dir,
        )),
        codex_auth_dir: Some(pin_auth_dir(
            config_path,
            config.codex_auth_dir.as_deref(),
            resolve_codex_auth_dir,
        )),
        proxy_url: config.server.proxy_url.clone(),
    }
}

/// 启动与 reload 共用的合并顺序:static → xai → codex,alias 冲突先合并者优先。
fn merge_all_providers(
    static_providers: Vec<ProviderConfig>,
    xai: Vec<ProviderConfig>,
    codex: Vec<ProviderConfig>,
) -> Vec<ProviderConfig> {
    merge_providers(merge_providers(static_providers, xai), codex)
}

/// 合并配置文件与动态注入的 providers(多账号暴露同一批模型)。
/// 仅按 alias 去重:alias 与已合并集合撞车时丢弃注入模型并告警。
/// name 允许重复;alias 可等于其他模型的 name。动态 provider 由后台拉取,
/// 用户不可控,不能让它把启动/刷新校验打挂。静态配置自身的 alias 冲突仍由启动校验硬失败。
fn merge_providers(
    mut base: Vec<ProviderConfig>,
    injected: Vec<ProviderConfig>,
) -> Vec<ProviderConfig> {
    let mut seen_aliases: std::collections::HashSet<String> = base
        .iter()
        .flat_map(|p| p.models.iter().map(|m| m.alias.clone()))
        .collect();
    for mut p in injected {
        p.models.retain(|m| {
            if seen_aliases.contains(&m.alias) {
                tracing::warn!(
                    "alias 冲突,丢弃 {} 的模型 {}(alias {})",
                    p.name,
                    m.name,
                    m.alias
                );
                false
            } else {
                seen_aliases.insert(m.alias.clone());
                true
            }
        });
        base.push(p);
    }
    base
}

/// 登录凭证已保存，重载失败只提示，不改变登录结果。
async fn reload_after_login(config_path: &str) {
    let result: Result<()> = async {
        let config = Config::load(config_path)?;
        let host = config.server.host.trim_matches(['[', ']']);
        let host = match host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(ip)) if ip.is_unspecified() => "127.0.0.1".into(),
            Ok(std::net::IpAddr::V6(ip)) if ip.is_unspecified() => "[::1]".into(),
            Ok(std::net::IpAddr::V6(ip)) => format!("[{ip}]"),
            _ => host.to_string(),
        };
        let url = format!("http://{host}:{}/reload", config.server.port);
        let response = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(2))
            .timeout(std::time::Duration::from_secs(30))
            .build()?
            .post(&url)
            .send()
            .await?;
        anyhow::ensure!(
            response.status().is_success(),
            "reload HTTP {}",
            response.status()
        );
        println!("已重载运行中的 ccextra: {url}");
        Ok(())
    }
    .await;
    if let Err(error) = result {
        eprintln!(
            "凭证已保存，自动重载未完成: {error}。服务未启动时下次启动生效，否则请手动 POST /reload。"
        );
    }
}

async fn cmd_xai_login(
    config_path: &str,
    auth_dir: Option<String>,
    no_browser: bool,
) -> Result<()> {
    let cfg = load_login_config(config_path)?;
    let proxy_url = cfg.server.proxy_url.clone();
    let opts = XAILoginOptions {
        auth_dir: xai_auth_dir_from(config_path, auth_dir),
        no_browser,
        proxy_url,
    };
    run_xai_login(opts).await?;
    reload_after_login(config_path).await;
    Ok(())
}

fn cmd_xai_status(config_path: &str, auth_dir: Option<String>) -> Result<()> {
    let dir = xai_auth_dir_from(config_path, auth_dir);
    let now = SystemTime::now();
    let entries = list_xai(&dir)?;
    if entries.is_empty() {
        println!("无 xAI 凭证: {}", dir.display());
        return Ok(());
    }
    println!("auth_dir: {}", dir.display());
    for (path, cred) in entries {
        let status = if cred.disabled {
            "disabled"
        } else if cred.is_fresh(now, XAI_REFRESH_SKEW_SECS) {
            "fresh"
        } else {
            "stale"
        };
        let email = if cred.email.is_empty() {
            "-"
        } else {
            cred.email.as_str()
        };
        let sub = if cred.sub.is_empty() {
            "-"
        } else {
            cred.sub.as_str()
        };
        println!(
            "{}  email={email}  sub={sub}  {status}  expired={}",
            path.file_name().unwrap_or_default().to_string_lossy(),
            if cred.expired.is_empty() {
                "-"
            } else {
                cred.expired.as_str()
            }
        );
    }
    Ok(())
}

async fn cmd_codex_login(
    config_path: &str,
    auth_dir: Option<String>,
    no_browser: bool,
    callback_port: Option<u16>,
) -> Result<()> {
    let cfg = load_login_config(config_path)?;
    let proxy_url = cfg.server.proxy_url.clone();
    let opts = CodexLoginOptions {
        auth_dir: codex_auth_dir_from(config_path, auth_dir),
        no_browser,
        callback_port: callback_port
            .unwrap_or(ccextra_server::codex::constants::DEFAULT_CALLBACK_PORT),
        proxy_url,
    };
    run_codex_login(opts).await?;
    reload_after_login(config_path).await;
    Ok(())
}

fn cmd_codex_status(config_path: &str, auth_dir: Option<String>) -> Result<()> {
    let dir = codex_auth_dir_from(config_path, auth_dir);
    let now = SystemTime::now();
    let entries = list_codex(&dir)?;
    if entries.is_empty() {
        println!("无 Codex 凭证: {}", dir.display());
        return Ok(());
    }
    println!("auth_dir: {}", dir.display());
    for (path, cred) in entries {
        let status = if cred.disabled {
            "disabled"
        } else if cred.is_fresh(now, ccextra_server::codex::constants::REFRESH_SKEW_SECS) {
            "fresh"
        } else {
            "stale"
        };
        let email = if cred.email.is_empty() {
            "-"
        } else {
            cred.email.as_str()
        };
        let account = if cred.account_id.is_empty() {
            "-"
        } else {
            cred.account_id.as_str()
        };
        let plan = if cred.plan_type.is_empty() {
            "-"
        } else {
            cred.plan_type.as_str()
        };
        println!(
            "{}  email={email}  account={account}  plan={plan}  {status}  expired={}",
            path.file_name().unwrap_or_default().to_string_lossy(),
            if cred.expired.is_empty() {
                "-"
            } else {
                cred.expired.as_str()
            }
        );
    }
    Ok(())
}

/// 构建 UserAgentSet(从配置或使用默认值)
fn build_user_agents(config: Option<&config::UserAgents>) -> UserAgentSet {
    const DEFAULT_CLAUDE_CLI: &str = "claude-cli/2.1.319";
    const DEFAULT_CODEX_TUI: &str = "codex_cli_rs/0.153.3 (Mac OS 26.6.2; arm64)";
    const DEFAULT_GROK_VERSION: &str = "1.0.46";

    UserAgentSet {
        claude_cli: Arc::new(
            config
                .and_then(|c| c.claude_cli.clone())
                .unwrap_or_else(|| DEFAULT_CLAUDE_CLI.to_string()),
        ),
        codex_tui: Arc::new(
            config
                .and_then(|c| c.codex_tui.clone())
                .unwrap_or_else(|| DEFAULT_CODEX_TUI.to_string()),
        ),
        grok_version: Arc::new(
            config
                .and_then(|c| c.grok_version.clone())
                .unwrap_or_else(|| DEFAULT_GROK_VERSION.to_string()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Config, ProviderConfig, build_user_agents, load_thinking_registry, merge_all_providers,
        merge_providers, oauth_proxy_config, pin_auth_dir, pin_path, with_pinned_log_dir,
    };
    use ccextra_core::route::{ModelConfig, Protocol};
    use ccextra_server::codex::resolve_auth_dir as resolve_codex_auth_dir;
    use ccextra_server::xai::resolve_auth_dir as resolve_xai_auth_dir;
    use std::io::Write;
    use std::path::{Path, PathBuf};

    #[test]
    fn grok_identity_defaults_to_current_pin_and_preserves_override() {
        assert_eq!(build_user_agents(None).grok_version.as_str(), "1.0.46");
        let config: super::config::UserAgents =
            yaml_serde::from_str("grok_version: '1.0.44'").unwrap();
        assert_eq!(
            build_user_agents(Some(&config)).grok_version.as_str(),
            "1.0.44"
        );
    }

    #[test]
    fn oauth_proxy_config_pins_dirs_next_to_config() {
        let config: Config = yaml_serde::from_str(
            r#"
server:
  host: 127.0.0.1
  port: 8222
  proxy_url: http://new-proxy:8080
providers:
  - name: static-provider
    protocol: claude
    base_url: https://example.invalid
    key: fixture-key
    models: []
normalize: { enabled: false, drift_detector: false, drift_tools_description: false }
logging: { level: info, request_body: false }
xai_auth_dir: new-xai
codex_auth_dir: new-codex
"#,
        )
        .unwrap();
        let oauth_proxy = oauth_proxy_config("/tmp/project/config.yaml", &config);
        assert_eq!(
            oauth_proxy.xai_auth_dir,
            Some(PathBuf::from("/tmp/project/new-xai"))
        );
        assert_eq!(
            oauth_proxy.codex_auth_dir,
            Some(PathBuf::from("/tmp/project/new-codex"))
        );
        assert_eq!(
            oauth_proxy.proxy_url.as_deref(),
            Some("http://new-proxy:8080")
        );
    }

    #[test]
    fn pin_default_next_to_config() {
        let dir = pin_auth_dir("/tmp/proj/config.yaml", None, resolve_codex_auth_dir);
        assert_eq!(dir, PathBuf::from("/tmp/proj/.cache/codex"));
        assert!(!dir.to_string_lossy().contains(".cli-proxy-api"));

        let xai_dir = pin_auth_dir("/tmp/proj/config.yaml", None, resolve_xai_auth_dir);
        assert_eq!(xai_dir, PathBuf::from("/tmp/proj/.cache/xai"));
    }

    #[test]
    fn pin_keeps_absolute_and_tilde() {
        assert_eq!(
            pin_auth_dir(
                "/tmp/proj/config.yaml",
                Some("/abs/creds"),
                resolve_codex_auth_dir
            ),
            PathBuf::from("/abs/creds")
        );
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap();
        assert_eq!(
            pin_auth_dir(
                "/tmp/proj/config.yaml",
                Some("~/.cli-proxy-api"),
                resolve_codex_auth_dir
            ),
            home.join(".cli-proxy-api")
        );
    }

    #[test]
    fn pin_path_relative_next_to_config() {
        assert_eq!(
            pin_path("/tmp/proj/config.yaml", "models.json"),
            PathBuf::from("/tmp/proj/models.json")
        );
        assert_eq!(
            pin_path("/tmp/proj/config.yaml", "/abs/models.json"),
            PathBuf::from("/abs/models.json")
        );
        assert_eq!(
            pin_path("/tmp/proj/config.yaml", "logs"),
            PathBuf::from("/tmp/proj/logs")
        );
    }

    /// 静态 provider 里一个模型,方便拼 merge 场景
    fn model(name: &str, alias: &str) -> ModelConfig {
        ModelConfig {
            name: name.into(),
            alias: alias.into(),
            max_input_tokens: None,
            max_tokens: None,
        }
    }

    fn provider(name: &str, models: Vec<ModelConfig>) -> ProviderConfig {
        ProviderConfig::new(
            name.into(),
            Protocol::Claude,
            vec!["https://example.invalid".into()],
            "fixture-key".into(),
            None,
            false,
            models,
        )
    }

    #[test]
    fn merge_all_providers_orders_static_xai_codex() {
        let merged = merge_all_providers(
            vec![provider("static", vec![model("s", "shared")])],
            vec![provider(
                "xai-sub",
                vec![model("x", "shared"), model("x2", "xai-only")],
            )],
            vec![provider(
                "codex-sub",
                vec![model("c", "xai-only"), model("c2", "codex-only")],
            )],
        );
        let names: Vec<_> = merged.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["static", "xai-sub", "codex-sub"]);
        let aliases =
            |i: usize| -> Vec<&str> { merged[i].models.iter().map(|m| m.alias.as_str()).collect() };
        assert_eq!(aliases(1), vec!["xai-only"], "alias 冲突时先合并者优先");
        assert_eq!(aliases(2), vec!["codex-only"]);
    }

    #[test]
    fn merge_providers_drops_injected_alias_collision() {
        let base = vec![provider("static", vec![model("m1", "alias-1")])];
        let injected = vec![provider("dynamic", vec![model("m2", "alias-1")])];
        let merged = merge_providers(base, injected);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[1].models.len(), 0);
    }

    /// name 可重复:注入模型 alias 与静态 alias 不同时即使 name 相同也保留
    #[test]
    fn merge_providers_keeps_injected_when_name_matches_but_alias_differs() {
        let base = vec![provider("static", vec![model("gemini-3-pro", "my-gemini")])];
        let injected = vec![provider(
            "dynamic",
            vec![model("gemini-3-pro", "gemini-3-pro")],
        )];
        let merged = merge_providers(base, injected);
        assert_eq!(merged[1].models.len(), 1);
        assert_eq!(merged[1].models[0].alias, "gemini-3-pro");
        // 合并结果通过启动校验(仅 alias 唯一)
        ccextra_core::route::validate_providers(&merged).unwrap();
    }

    #[test]
    fn merge_providers_keeps_non_conflicting_model() {
        let base = vec![provider("static", vec![model("m1", "alias-1")])];
        let injected = vec![provider("dynamic", vec![model("m2", "alias-2")])];
        let merged = merge_providers(base, injected);
        assert_eq!(merged[1].models.len(), 1);
        ccextra_core::route::validate_providers(&merged).unwrap();
    }

    #[test]
    fn with_pinned_log_dir_sets_config_sibling_logs() {
        use ccextra_server::http::LoggingConfig;
        let logging = with_pinned_log_dir(
            LoggingConfig {
                level: "info".into(),
                request_body: true,
                log_dir: None,
            },
            "/tmp/proj/config.yaml",
        );
        assert_eq!(
            logging.log_dir.as_deref(),
            Some(Path::new("/tmp/proj/logs"))
        );
    }

    #[test]
    fn load_thinking_registry_missing_is_empty() {
        let reg = load_thinking_registry("/tmp/does-not-exist/config.yaml", None).unwrap();
        assert!(reg.is_empty());
    }

    #[test]
    fn load_thinking_registry_parses_file() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models.json");
        std::fs::write(
            &models,
            r#"{"models":[{"id":"gpt-6-astra","reasoning_levels":["low","medium"]}]}"#,
        )
        .unwrap();
        let cfg = dir.path().join("config.yaml");
        let mut f = std::fs::File::create(&cfg).unwrap();
        f.write_all(b"unused").unwrap();
        let reg = load_thinking_registry(cfg.to_str().unwrap(), None).unwrap();
        assert_eq!(reg.len(), 1);
        assert_eq!(reg[0].id, "gpt-6-astra");
    }

    #[test]
    fn load_thinking_registry_bad_json_errors() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models.json");
        std::fs::write(&models, "{not-json").unwrap();
        let cfg = dir.path().join("config.yaml");
        std::fs::write(&cfg, "unused").unwrap();
        let err = load_thinking_registry(cfg.to_str().unwrap(), None).unwrap_err();
        assert!(
            err.to_string().contains("reasoning") || err.to_string().contains("解析"),
            "unexpected err: {err}"
        );
    }
}
