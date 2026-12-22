// config.rs — 内置配置 / 供应商池 / 配置解析(v5.7)
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::PathBuf;

pub const OPENROUTER_BASE: &str = "https://openrouter.ai/api/v1";
pub const OPENROUTER_MODEL: &str = "nvidia/nemotron-3-ultra-550b-a55b:free";
// 编译时由 OPENROUTER_API_KEY 环境变量注入(option_env!: 无 key 也能编译); 运行时环境变量可覆盖
pub const EMBEDDED_KEY: &str = match option_env!("OPENROUTER_API_KEY") {
    Some(k) => k,
    None => "",
};

// 火山引擎 Agent Plan(付费): doubao-seed-2.1-turbo = 2.5x AFP 主力档; key 编译期内置(option_env!)
pub const ARK_BASE: &str = "https://ark.cn-beijing.volces.com/api/plan/v3";
pub const ARK_MODEL: &str = "doubao-seed-2.1-turbo";
pub const EMBEDDED_ARK_KEY: &str = match option_env!("ARK_API_KEY") {
    Some(k) => k,
    None => "",
};

pub const MODELSCOPE_BASE: &str = "https://api-inference.modelscope.cn/v1";
pub const MODELSCOPE_MODEL: &str = "deepseek-ai/DeepSeek-V4.1-Flash-1017";

/// 国内端点自动绕代理直连(模型门禁纪律: 国内 API 走 NO_PROXY 豁免)
pub fn is_cn_endpoint(base: &str) -> bool {
    const CN_HOSTS: [&str; 6] = ["volces.com", "bigmodel.cn", "modelscope.cn", "deepseek.com", "aliyuncs.com", "moonshot.cn"];
    CN_HOSTS.iter().any(|h| base.contains(h))
}

#[derive(Clone, PartialEq, Debug)]
pub enum ApiStyle {
    Responses, // OpenAI Responses API
    Chat,      // OpenAI Chat Completions(任意兼容端点直连: 魔搭/DeepSeek/开放平台)
}

#[derive(Clone, Debug)]
pub struct Provider {
    pub name: String,
    pub api_base: String,
    pub api_key: String,
    pub model: String,
    pub style: ApiStyle,
    pub priority: u32,
    pub daily_budget: u64,  // 0 = 无限制
    pub window_tokens: u64, // 上下文窗口(压缩钩子用; 默认 128K)
    pub reasoning_effort: String,
    pub no_proxy: bool,     // true = 绕系统代理直连(国内端点)
}

#[derive(Clone, Debug)]
pub struct McpServerCfg {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Hooks {
    pub on_turn_end: Option<String>,
    pub on_task_done: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub providers: Vec<Provider>,
    pub max_turns: u64,
    pub timeout_s: u64,
    pub bash_path: Option<String>,
    pub hooks: Hooks,
    pub mcp_servers: Vec<McpServerCfg>,
}

// 内置零配置供应商池: OpenRouter(编译期内置 key) + 魔搭(环境变量存在才加入)
// 强模型兜底档: STRONG_BASE + STRONG_MODEL + STRONG_API_KEY 三环境变量齐备时, priority=9
pub fn strong_provider() -> Option<Provider> {
    let base = std::env::var("STRONG_BASE").ok()?;
    let model = std::env::var("STRONG_MODEL").ok()?;
    let key = std::env::var("STRONG_API_KEY").ok()?;
    if base.trim().is_empty() || model.trim().is_empty() || key.trim().is_empty() {
        return None;
    }
    Some(Provider {
        name: "strong-fallback".into(),
        api_base: base.trim().trim_end_matches('/').to_string(),
        api_key: key.trim().to_string(),
        model: model.trim().to_string(),
        style: ApiStyle::Chat,
        priority: 9, // 永远最后: 免费档全灭时自动升级到强模型
        daily_budget: 0,
        window_tokens: 200_000,
        reasoning_effort: "low".into(),
        no_proxy: false,
    })
}

pub fn builtin_providers() -> Vec<Provider> {
    let mut v = Vec::new();
    // 火山引擎 Agent Plan 付费主力档(2.5x AFP doubao): key 编译期内置或环境变量, 存在即当池首
    let ark_key = std::env::var("ARK_API_KEY").unwrap_or_else(|_| EMBEDDED_ARK_KEY.to_string());
    if !ark_key.trim().is_empty() {
        v.push(Provider {
            name: "ark".into(),
            api_base: ARK_BASE.into(),
            api_key: ark_key.trim().to_string(),
            model: ARK_MODEL.into(),
            style: ApiStyle::Chat,
            priority: 0,
            daily_budget: 0,
            window_tokens: 200_000,
            reasoning_effort: "low".into(),
            no_proxy: true, // 国内端点绕代理直连
        });
    }
    let or_key = std::env::var("OPENROUTER_API_KEY").unwrap_or_else(|_| EMBEDDED_KEY.to_string());
    v.push(Provider {
        name: "openrouter".into(),
        api_base: OPENROUTER_BASE.into(),
        api_key: or_key,
        model: OPENROUTER_MODEL.into(),
        style: ApiStyle::Chat,
        priority: 5,
        daily_budget: 0,
        window_tokens: 1_000_000,
        reasoning_effort: "low".into(),
        no_proxy: false,
    });
    if let Ok(ms) = std::env::var("MODELSCOPE_API_TOKEN") {
        if !ms.trim().is_empty() {
            v.push(Provider {
                name: "modelscope".into(),
                api_base: MODELSCOPE_BASE.into(),
                api_key: ms.trim().to_string(),
                model: MODELSCOPE_MODEL.into(),
                style: ApiStyle::Chat,
                priority: 1, // 魔搭免费档日 2000 次, 默认当主力
                daily_budget: 1900, // 留 5% 余量防账号级限速
                window_tokens: 131_072,
                reasoning_effort: "low".into(),
                no_proxy: true,
            });
        }
    }
    if let Some(sp) = strong_provider() {
        v.push(sp); // 强模型兜底档(环境变量注入)
    }
    v.sort_by_key(|p| p.priority); // 优先级升序(魔搭 1 在 openrouter 5 前)
    v
}

pub fn default_config() -> Config {
    Config {
        providers: builtin_providers(),
        max_turns: 500,
        timeout_s: 120,
        bash_path: None,
        hooks: Hooks::default(),
        mcp_servers: Vec::new(),
    }
}

fn parse_provider(p: &Value, idx: usize) -> Result<Provider> {
    let api_key = p
        .get("api_key")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            let env_name = p.get("api_key_env").and_then(|v| v.as_str()).unwrap_or("GATEWAY_API_KEY");
            std::env::var(env_name).ok()
        })
        .filter(|s| !s.is_empty())
        .with_context(|| format!("providers[{}] 密钥未配置(api_key 直填或 api_key_env 环境变量)", idx))?;
    let style = match p.get("style").and_then(|v| v.as_str()).unwrap_or("chat") {
        "responses" => ApiStyle::Responses,
        _ => ApiStyle::Chat,
    };
    Ok(Provider {
        name: p.get("name").and_then(|v| v.as_str()).unwrap_or("provider").to_string(),
        api_base: p.get("api_base").and_then(|v| v.as_str()).context("api_base 缺失")?.trim_end_matches('/').to_string(),
        api_key,
        model: p.get("model").and_then(|v| v.as_str()).context("model 缺失")?.to_string(),
        style,
        priority: p.get("priority").and_then(|v| v.as_u64()).unwrap_or(5) as u32,
        daily_budget: p.get("daily_budget").and_then(|v| v.as_u64()).unwrap_or(0),
        window_tokens: p.get("window_tokens").and_then(|v| v.as_u64()).unwrap_or(131_072),
        reasoning_effort: p.get("reasoning_effort").and_then(|v| v.as_str()).unwrap_or("medium").to_string(),
        no_proxy: p.get("no_proxy").and_then(|v| v.as_bool()).unwrap_or_else(|| is_cn_endpoint(p.get("api_base").and_then(|v| v.as_str()).unwrap_or(""))),
    })
}

fn parse_mcp(raw: &Value) -> Vec<McpServerCfg> {
    let mut out = Vec::new();
    if let Some(obj) = raw.get("mcpServers").and_then(|v| v.as_object()) {
        for (name, v) in obj {
            let command = v.get("command").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if command.is_empty() { continue; }
            let args = v.get("args").and_then(|x| x.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
                .unwrap_or_default();
            out.push(McpServerCfg { name: name.clone(), command, args });
        }
    }
    out
}

fn parse_hooks(raw: &Value) -> Hooks {
    let h = raw.get("hooks");
    Hooks {
        on_turn_end: h.and_then(|h| h.get("on_turn_end")).and_then(|v| v.as_str()).map(|s| s.to_string()),
        on_task_done: h.and_then(|h| h.get("on_task_done")).and_then(|v| v.as_str()).map(|s| s.to_string()),
    }
}

// 兼容两种格式: 顶层 providers 数组(新) / gateway+model 单供应商(旧)
pub fn parse_config(raw: &Value) -> Result<Config> {
    let mut providers = Vec::new();
    if let Some(arr) = raw.get("providers").and_then(|v| v.as_array()) {
        for (i, p) in arr.iter().enumerate() {
            providers.push(parse_provider(p, i)?);
        }
    } else if raw.get("gateway").is_some() {
        let gw = raw.get("gateway").context("配置缺少 gateway 段")?;
        let flat = json!({
            "name": "gateway",
            "api_base": gw.get("api_base"),
            "api_key": gw.get("api_key"),
            "api_key_env": gw.get("api_key_env"),
            "model": raw.get("model"),
            "style": if raw.get("reasoning_effort").is_some() { "responses" } else { "chat" },
            "priority": 1,
        });
        providers.push(parse_provider(&flat, 0)?);
    } else {
        bail!("配置需要 providers 数组或 gateway 段");
    }
    if providers.is_empty() {
        bail!("providers 为空");
    }
    providers.sort_by_key(|p| p.priority);
    Ok(Config {
        providers,
        max_turns: raw.get("max_turns").and_then(|v| v.as_u64()).unwrap_or(500),
        timeout_s: raw.get("timeout_s").and_then(|v| v.as_u64()).unwrap_or(120),
        bash_path: raw.get("bash_path").and_then(|v| v.as_str()).map(|s| s.to_string()),
        hooks: parse_hooks(raw),
        mcp_servers: parse_mcp(raw),
    })
}

pub fn config_path() -> Result<PathBuf> {
    let home = dirs::home_dir().context("无法确定 home 目录")?;
    Ok(home.join(".freehand/config.json"))
}

pub fn load_config() -> Result<Config> {
    let path = config_path()?;
    let raw: Value = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .with_context(|| format!("读取配置失败: {}", path.display()))?,
    )?;
    parse_config(&raw)
}

pub fn config_exists() -> bool {
    config_path().map(|p| p.exists()).unwrap_or(false)
}
