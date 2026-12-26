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

// 硅基流动免费档(编译期内置 key, option_env!: 无 key 也能编译); 模型=用户亲核免费清单(2026-12-12)
pub const SILICONFLOW_BASE: &str = "https://api.siliconflow.cn/v1";
pub const SILICONFLOW_MODEL: &str = "Qwen/Qwen2.5-7B-Instruct";
pub const EMBEDDED_SF_KEY: &str = match option_env!("SILICONFLOW_API_KEY") {
    Some(k) => k,
    None => "",
};

/// 单次 LLM 请求超时(秒): 原硬编码 600s, 一次卡死即拖垮串行队列
pub const DEFAULT_LLM_TIMEOUT_S: u64 = 180;
/// 每任务墙钟预算(秒): 到点即停(终态 timeout); 0 = 不限
pub const DEFAULT_TASK_TIMEOUT_S: u64 = 1800;

/// 国内端点自动绕代理直连(模型门禁纪律: 国内 API 走 NO_PROXY 豁免)
pub fn is_cn_endpoint(base: &str) -> bool {
    const CN_HOSTS: [&str; 7] = ["volces.com", "bigmodel.cn", "modelscope.cn", "siliconflow.cn", "deepseek.com", "aliyuncs.com", "moonshot.cn"];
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
    pub llm_timeout_s: u64, // 单次 LLM 请求超时(秒)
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
    pub llm_timeout_s: u64,   // 供应商级未指定时的默认
    pub task_timeout_s: u64,  // 每任务墙钟预算(0 = 不限)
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
        llm_timeout_s: DEFAULT_LLM_TIMEOUT_S,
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
            llm_timeout_s: DEFAULT_LLM_TIMEOUT_S,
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
        llm_timeout_s: DEFAULT_LLM_TIMEOUT_S,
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
                llm_timeout_s: DEFAULT_LLM_TIMEOUT_S,
            });
        }
    }
    // 硅基流动免费档: key 来源 = 环境变量 > 编译期内置; 存在即入池
    let sf_key = std::env::var("SILICONFLOW_API_KEY").unwrap_or_else(|_| EMBEDDED_SF_KEY.to_string());
    if !sf_key.trim().is_empty() {
        v.push(Provider {
            name: "siliconflow".into(),
            api_base: SILICONFLOW_BASE.into(),
            api_key: sf_key.trim().to_string(),
            model: SILICONFLOW_MODEL.into(),
            style: ApiStyle::Chat,
            priority: 2, // 魔搭限流/超额时接棒(免费快档, 账号级 RPM 2000/TPM 500K)
            daily_budget: 0,
            window_tokens: 32_768, // Qwen2.5-7B 32K 窗口
            reasoning_effort: "low".into(),
            no_proxy: true, // 国内端点绕代理直连
            llm_timeout_s: DEFAULT_LLM_TIMEOUT_S,
        });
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
        llm_timeout_s: DEFAULT_LLM_TIMEOUT_S,
        task_timeout_s: DEFAULT_TASK_TIMEOUT_S,
        bash_path: None,
        hooks: Hooks::default(),
        mcp_servers: Vec::new(),
    }
}

fn parse_provider(p: &Value, idx: usize, default_llm_timeout: u64) -> Result<Provider> {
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
        llm_timeout_s: p.get("llm_timeout_s").and_then(|v| v.as_u64()).filter(|s| *s > 0).unwrap_or(default_llm_timeout),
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
    let llm_timeout_s = raw.get("llm_timeout_s").and_then(|v| v.as_u64()).filter(|s| *s > 0).unwrap_or(DEFAULT_LLM_TIMEOUT_S);
    let task_timeout_s = raw.get("task_timeout_s").and_then(|v| v.as_u64()).unwrap_or(DEFAULT_TASK_TIMEOUT_S);
    let mut providers = Vec::new();
    if let Some(arr) = raw.get("providers").and_then(|v| v.as_array()) {
        for (i, p) in arr.iter().enumerate() {
            providers.push(parse_provider(p, i, llm_timeout_s)?);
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
        providers.push(parse_provider(&flat, 0, llm_timeout_s)?);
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
        llm_timeout_s,
        task_timeout_s,
        bash_path: raw.get("bash_path").and_then(|v| v.as_str()).map(|s| s.to_string()),
        hooks: parse_hooks(raw),
        mcp_servers: parse_mcp(raw),
    })
}

/// 配置文件路径: 环境变量 FREEHAND_CONFIG 可指到别处(多套配置/测试隔离), 默认 ~/.freehand/config.json
pub fn config_path() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("FREEHAND_CONFIG") {
        if !p.trim().is_empty() {
            return Ok(PathBuf::from(p.trim()));
        }
    }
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

/// 完整加载: 文件不存在/解析失败 → 内置档(提示走 stderr); 强模型档(STRONG_* 环境变量)注入
/// 无头 / 交互 / daemon 统一走这里, 保证三者行为一致
pub fn load_config_full() -> Config {
    let mut cfg = if config_exists() {
        match load_config() {
            Ok(c) => {
                eprintln!("[config] 已加载 {}", config_path().unwrap_or_default().display());
                c
            }
            Err(e) => {
                eprintln!("[config] 配置解析失败, 使用内置免费档: {}", e);
                default_config()
            }
        }
    } else {
        default_config()
    };
    if let Some(sp) = strong_provider() {
        if !cfg.providers.iter().any(|p| p.name == sp.name) {
            cfg.providers.push(sp);
            cfg.providers.sort_by_key(|p| p.priority);
        }
    }
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_timeouts_have_defaults_and_overrides() {
        let c = default_config();
        assert_eq!(c.llm_timeout_s, DEFAULT_LLM_TIMEOUT_S);
        assert_eq!(c.task_timeout_s, DEFAULT_TASK_TIMEOUT_S);
        assert!(c.providers.iter().all(|p| p.llm_timeout_s == DEFAULT_LLM_TIMEOUT_S));
        let raw: Value = serde_json::from_str(r#"{"llm_timeout_s": 90, "task_timeout_s": 0, "providers":[
            {"name":"a","api_key":"k","api_base":"https://x.test/v1","model":"m"},
            {"name":"b","api_key":"k","api_base":"https://x.test/v1","model":"m","llm_timeout_s": 300}
        ]}"#).unwrap();
        let c = parse_config(&raw).unwrap();
        assert_eq!(c.llm_timeout_s, 90);
        assert_eq!(c.task_timeout_s, 0);
        assert_eq!(c.providers[0].llm_timeout_s, 90); // a: 继承顶层
        assert_eq!(c.providers[1].llm_timeout_s, 300); // b: 供应商级覆盖
        // 旧格式(无新键)兼容: 取默认
        let legacy: Value = serde_json::from_str(r#"{"providers":[{"name":"a","api_key":"k","api_base":"https://x/v1","model":"m"}]}"#).unwrap();
        let c = parse_config(&legacy).unwrap();
        assert_eq!((c.task_timeout_s, c.llm_timeout_s), (DEFAULT_TASK_TIMEOUT_S, DEFAULT_LLM_TIMEOUT_S));
    }
}
