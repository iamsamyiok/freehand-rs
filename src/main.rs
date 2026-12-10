// freehand-rs v3 — Rust 重写的 Freehand CLI 产品版
// 双击即开: 内置 OpenRouter 免费档 + 环境变量注入魔搭免费档, 零配置双保险
// v3 新增: 内置 LLM 分流 — 多供应商优先级池 / 错误分类 / 智能重试 / 自动切换
//          熔断冷却 + 日配额预算, 跨进程状态落盘(~/.freehand/state.json)
// 兼容: ~/.freehand/config.json 单 gateway 段(旧格式)或 providers 数组(新格式)
// -p "任务" 无头模式 / -c 续会话 / bash_path 自动检测 Git Bash / 中文控制台 UTF-8

use anyhow::{bail, Context, Result};
use clap::Parser;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};

// ---------------- 内置配置(编译期注入 OpenRouter 免费档) ----------------
const OPENROUTER_BASE: &str = "https://openrouter.ai/api/v1";
const OPENROUTER_MODEL: &str = "nvidia/nemotron-3-ultra-550b-a55b:free";
// 编译时由 OPENROUTER_API_KEY 环境变量注入(option_env!: 无 key 也能编译); 运行时环境变量可覆盖
const EMBEDDED_KEY: &str = match option_env!("OPENROUTER_API_KEY") {
    Some(k) => k,
    None => "",
};

const MODELSCOPE_BASE: &str = "https://api-inference.modelscope.cn/v1";
const MODELSCOPE_MODEL: &str = "deepseek-ai/DeepSeek-V4.1-Flash-1017";

// ---------------- 系统提示词(忠实复刻 Freehand prompt.md, ~200词) ----------------
const PROMPT_TEMPLATE: &str = r#"You are a coding agent. You run inside a minimal framework: one loop that sends this conversation to you, executes the tools you call, and appends their results. Nothing else is decided for you. How you approach the task, how you use your context, and so on are all yours to manage. We do not restrict how you complete the task; your goal is to complete it as efficiently and accurately as possible, giving it your best effort.

Tool: bash.

Your editable context is stored in {transcript_path}. The framework writes it after every turn. You can edit it to remove, shorten or reorganize anything; if the file changes, your version is what gets sent next. Good context management should reduce overhead and remove irrelevant information from the context so you can stay more focused and do better work. To view an image, add it as {image_part} to {transcript_path}; you will see it on the next turn.

After each turn the framework appends one line with the turn number, the current context size, tokens and cost so far, and elapsed time. When the task is done, reply without calling a tool: that reply ends the task, so say what was produced and where."#;

// ---------------- Windows 控制台 UTF-8(中文输入输出) ----------------
fn fix_console_cp() {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("cmd")
            .args(["/c", "chcp", "65001"])
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .output();
    }
}

// ---------------- bash 路径自动检测 ----------------
fn detect_bash_explicit() -> Option<String> {
    #[cfg(windows)]
    {
        for p in [
            "C:/Program Files/Git/bin/bash.exe",
            "C:/Program Files/Git/usr/bin/bash.exe",
            "C:/Program Files (x86)/Git/bin/bash.exe",
            "C:/cygwin64/bin/bash.exe",
        ] {
            if Path::new(p).exists() {
                return Some(p.to_string());
            }
        }
        // PATH 里的 bash, 排除 System32(WSL 启动器)
        if let Ok(paths) = std::env::var("PATH") {
            for dir in std::env::split_paths(&paths) {
                let cand = dir.join("bash.exe");
                if cand.exists() && !dir.to_string_lossy().to_lowercase().contains("system32") {
                    return Some(cand.to_string_lossy().into_owned());
                }
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        Some("bash".to_string())
    }
}

fn resolve_bash(bash_path: &Option<String>) -> String {
    if let Some(p) = bash_path {
        return p.clone();
    }
    // Windows: CreateProcess 搜索顺序 System32 先于 PATH → "bash" 会命中 WSL 启动器
    // (无发行版时输出中文安装提示, 经管道即"乱码"+exit1)。显式找 Git Bash 真身。
    #[cfg(windows)]
    {
        for p in ["C:/Program Files/Git/bin/bash.exe", "C:/Program Files (x86)/Git/bin/bash.exe"] {
            if Path::new(p).exists() {
                return p.to_string();
            }
        }
    }
    "bash".to_string()
}

// ---------------- 供应商与分流 ----------------
#[derive(Clone, PartialEq)]
enum ApiStyle {
    Responses, // OpenAI Responses API
    Chat,      // OpenAI Chat Completions(任意兼容端点直连: 魔搭/DeepSeek/开放平台)
}

#[derive(Clone)]
struct Provider {
    name: String,
    api_base: String,
    api_key: String,
    model: String,
    style: ApiStyle,
    priority: u32,
    daily_budget: u64,     // 0 = 无限制
    window_tokens: u64,    // 上下文窗口(压缩钩子用; 默认 128K)
    reasoning_effort: String,
}

#[derive(Clone)]
struct Config {
    providers: Vec<Provider>,
    max_turns: u64,
    timeout_s: u64,
    bash_path: Option<String>,
}

// 内置零配置供应商池: OpenRouter(编译期内置 key) + 魔搭(环境变量存在才加入)
// ---------------- 升级5: 强模型兜底档(环境变量注入, 存在即生效) ----------------
// STRONG_BASE + STRONG_MODEL + STRONG_API_KEY 三个环境变量齐备时, 自动加入 priority=9 强模型档
fn strong_provider() -> Option<Provider> {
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
    })
}

// ---------------- 升级1: git 自动检查点 ----------------
// 任务每 2 轮对当前工作目录 git add -A + commit(写坏可回滚); 无 git 环境静默跳过
fn git_checkpoint(turn: u64, headless: bool) {
    // 仅无头模式做 git 检查点: 双击交互模式不做, 避免在用户目录(下载夹等)乱建 git 仓库
    if !headless || turn % 2 != 0 {
        return;
    }
    use std::process::Command;
    let in_repo = {
        let mut c = Command::new("git");
        c.args(["rev-parse", "--is-inside-work-tree"]);
        matches!(c.output(), Ok(o) if o.status.success())
    };
    if !in_repo {
        let mut i2 = Command::new("git");
        i2.args(["init"]).arg(".");
        let _ = i2.output();
    }
    let mut add = Command::new("git");
    add.args(["add", "-A"]);
    let _ = add.output();
    let mut cm = Command::new("git");
    cm.args(["commit", "-m", &format!("checkpoint: after turn {} (freehand-rs auto)", turn)]);
    let ok = matches!(cm.output(), Ok(o) if o.status.success());
    if ok && headless {
        eprintln!("[git] checkpoint 已提交(turn {})", turn);
    }
}

// ---------------- 升级6: shell 自动降级(bash 无 → PowerShell, Windows 双击即用) ----------------
#[derive(Clone, Copy, PartialEq, Debug)]
enum ShellKind {
    Bash,
    PowerShell,
}

static SHELL_KIND: std::sync::OnceLock<ShellKind> = std::sync::OnceLock::new();

fn shell_kind() -> ShellKind {
    *SHELL_KIND.get_or_init(|| {
        // 用户显式覆盖开关: FREEHAND_SHELL=powershell / bash
        if let Ok(s) = std::env::var("FREEHAND_SHELL") {
            if s.eq_ignore_ascii_case("powershell") {
                return ShellKind::PowerShell;
            }
            if s.eq_ignore_ascii_case("bash") {
                return ShellKind::Bash;
            }
        }
        // bash 实际可用(Git Bash 安装/PATH 非 System32 命中) → Bash
        let probe = resolve_bash(&None);
        if probe != "bash" {
            return ShellKind::Bash; // 找到了 Git Bash 真身
        }
        // 裸 "bash": 再验证一次是否真的能跑(Windows 裸 bash 常缺失/是 WSL 启动器)
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let ok = std::process::Command::new("bash")
                .args(["-c", "echo ok"])
                .creation_flags(0x08000000)
                .output()
                .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "ok")
                .unwrap_or(false);
            if ok {
                return ShellKind::Bash;
            }
            return ShellKind::PowerShell; // Windows 必有 PowerShell
        }
        #[cfg(not(windows))]
        {
            ShellKind::Bash
        }
    })
}

fn shell_tool_spec(kind: ShellKind) -> Value {
    let desc = match kind {
        ShellKind::Bash => "Run a shell command (bash -lc). Returns combined stdout+stderr and the exit code; killed after timeout_s seconds. You can use curl for network requests (e.g. fetch weather/API data). For long jobs: nohup CMD > LOG 2>&1 & then read LOG later.".to_string(),
        ShellKind::PowerShell => "Run a command via Windows PowerShell (powershell -NoProfile -Command). Returns combined output and exit code; killed after timeout_s seconds. Use PowerShell syntax (Get-Content, Invoke-RestMethod for network/API calls, $env: vars). For long jobs use Start-Process detached. The machine is Windows — paths like C:\\\\ work natively.".to_string(),
    };
    json!({
        "type": "function",
        "name": "shell",
        "description": desc,
        "parameters": {
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "timeout_s": {"type": "integer", "description": "seconds before the command is killed"}
            },
            "required": ["command"],
            "additionalProperties": false
        }
    })
}

async fn run_shell(kind: ShellKind, program: &str, command: &str, timeout_s: u64) -> String {
    use tokio::process::Command;
    let mut cmd = Command::new(program);
    match kind {
        ShellKind::Bash => {
            cmd.arg("-lc").arg(command);
        }
        ShellKind::PowerShell => {
            cmd.args(["-NoProfile", "-Command"]).arg(command);
        }
    }
    let child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return format!("shell: spawn failed: {}", e),
    };
    let res = tokio::time::timeout(std::time::Duration::from_secs(timeout_s), child.wait_with_output()).await;
    match res {
        Err(_) => format!(
            "shell: TIMEOUT after {}s — the process was killed. For a long job, start it detached and log to a file, then read the log later.",
            timeout_s
        ),
        Ok(Err(e)) => format!("shell: wait failed: {}", e),
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            let code = out.status.code().unwrap_or(-1);
            if text.trim().is_empty() {
                format!("[exit code: {}]", code)
            } else {
                format!("{}\n[exit code: {}]", text.trim_end(), code)
            }
        }
    }
}

fn builtin_providers() -> Vec<Provider> {
    let mut v = Vec::new();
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
            });
        }
    }
    if let Some(sp) = strong_provider() {
        v.push(sp); // 升级5: 强模型兜底档(环境变量注入)
    }
    v.sort_by_key(|p| p.priority); // 优先级升序(魔搭 1 在 openrouter 5 前)
    v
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
    })
}

// 兼容两种格式: 顶层 providers 数组(新) / gateway+model 单供应商(旧)
fn parse_config(raw: &Value) -> Result<Config> {
    let mut providers = Vec::new();
    if let Some(arr) = raw.get("providers").and_then(|v| v.as_array()) {
        for (i, p) in arr.iter().enumerate() {
            providers.push(parse_provider(p, i)?);
        }
    } else if raw.get("gateway").is_some() {
        // 旧单供应商格式 → 转成 1 元素池(复用 gateway 的 api_base/api_key/model)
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
        max_turns: raw.get("max_turns").and_then(|v| v.as_u64()).unwrap_or(10_000_000_000),
        timeout_s: raw.get("timeout_s").and_then(|v| v.as_u64()).unwrap_or(120),
        bash_path: raw.get("bash_path").and_then(|v| v.as_str()).map(|s| s.to_string()),
    })
}

fn config_path() -> Result<PathBuf> {
    let home = dirs::home_dir().context("无法确定 home 目录")?;
    Ok(home.join(".freehand/config.json"))
}

fn load_config() -> Result<Config> {
    let path = config_path()?;
    let raw: Value = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .with_context(|| format!("读取配置失败: {}", path.display()))?,
    )?;
    parse_config(&raw)
}

// ---------------- 跨进程分流状态(~/.freehand/state.json) ----------------
#[derive(Default)]
struct RouterState {
    day: String,
    used: std::collections::HashMap<String, u64>,
    cooldown_until: std::collections::HashMap<String, u64>,
}

fn state_path() -> Result<PathBuf> {
    let home = dirs::home_dir().context("无法确定 home 目录")?;
    Ok(home.join(".freehand/state.json"))
}

fn today_stamp() -> String {
    // 本地日期(简化: 秒级时间戳 → 天数, 用于日配额重置)
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    format!("{}", secs / 86400)
}

impl RouterState {
    fn load() -> RouterState {
        let mut st = RouterState {
            day: today_stamp(),
            used: std::collections::HashMap::new(),
            cooldown_until: std::collections::HashMap::new(),
        };
        if let Ok(txt) = std::fs::read_to_string(state_path().unwrap_or_default()) {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                if v["day"].as_str() == Some(&st.day) {
                    if let Some(m) = v["used"].as_object() {
                        for (k, x) in m {
                            if let Some(n) = x.as_u64() { st.used.insert(k.clone(), n); }
                        }
                    }
                    if let Some(m) = v["cooldown_until"].as_object() {
                        for (k, x) in m {
                            if let Some(n) = x.as_u64() { st.cooldown_until.insert(k.clone(), n); }
                        }
                    }
                }
            }
        }
        st
    }

    fn save(&self) {
        let v = json!({
            "day": self.day,
            "used": self.used,
            "cooldown_until": self.cooldown_until,
        });
        if let Ok(p) = state_path() {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&p, serde_json::to_string(&v).unwrap_or_default());
        }
    }

    fn available(&self, p: &Provider) -> bool {
        // 冷却中?
        if let Some(&until) = self.cooldown_until.get(&p.name) {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
            if now < until {
                return false;
            }
        }
        // 预算尽? max(1, floor(budget*0.95)) 语义(与 llm-resilience 一致)
        if p.daily_budget > 0 {
            let line = std::cmp::max(1, (p.daily_budget as f64 * 0.95) as u64);
            if self.used.get(&p.name).copied().unwrap_or(0) >= line {
                return false;
            }
        }
        true
    }

    fn consume(&mut self, p: &Provider) {
        *self.used.entry(p.name.clone()).or_insert(0) += 1;
        self.save();
    }

    fn cool_down(&mut self, p: &Provider, secs: u64) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        self.cooldown_until.insert(p.name.clone(), now + secs);
        self.save();
    }
}

// ---------------- 错误分类(决定重试/切换) ----------------
enum ErrClass {
    Retry,  // 429/5xx/网络: 同家退避重试
    Switch, // 配额/模型不可用: 冷却后切下一家
}

fn classify_status(status: u16, body: &str) -> ErrClass {
    match status {
        429 => ErrClass::Retry,
        401 | 403 | 404 => ErrClass::Switch,
        402 => ErrClass::Switch,
        400 | 422 => {
            if body.contains("no provider supported") || body.contains("does not exist") {
                ErrClass::Switch
            } else {
                ErrClass::Switch // 参数错误重试无意义
            }
        }
        500..=599 => ErrClass::Retry,
        _ => ErrClass::Retry,
    }
}

fn cooldown_secs(status: u16) -> u64 {
    match status {
        429 => 600,        // 限速 10 分钟
        402 => 3600,       // 配额 1 小时(等重置)
        401 | 403 => 1800, // 认证 30 分钟
        404 => 3600,       // 模型下线 1 小时
        _ => 300,          // 其他 5 分钟
    }
}

// ---------------- 近似 token 计量(chars/4, v1 简化, 误差±10%) ----------------
fn approx_tokens(s: &str) -> u64 {
    (s.chars().count() as u64).div_ceil(4)
}

// ---------------- 会话 ----------------
struct Session {
    dir: PathBuf,
    items: Vec<Value>,
    turn: u64,
    in_tok: u64,
    cached_tok: u64,
    out_tok: u64,
    started: std::time::Instant,
}

fn chrono_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    format!("{}", secs)
}

impl Session {
    fn new(home: &Path, resume: bool) -> Result<Session> {
        let sess_root = home.join(".freehand/sessions");
        std::fs::create_dir_all(&sess_root)?;
        let dir = if resume {
            let mut dirs: Vec<(PathBuf, std::time::SystemTime)> = std::fs::read_dir(&sess_root)?
                .filter_map(|e| e.ok())
                .map(|e| (e.path(), e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::SystemTime::UNIX_EPOCH)))
                .collect();
            dirs.sort_by_key(|(_, t)| *t);
            dirs.pop().map(|(p, _)| p).context("没有可续接的会话")?
        } else {
            let d = sess_root.join(format!("sess-{}", chrono_stamp()));
            std::fs::create_dir_all(&d)?;
            d
        };
        let transcript = dir.join("transcript.json");
        let items = if transcript.exists() {
            let v: Value = serde_json::from_str(&std::fs::read_to_string(&transcript)?)?;
            v.get("items").and_then(|i| i.as_array()).cloned().unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok(Session {
            dir,
            items,
            turn: 0,
            in_tok: 0,
            cached_tok: 0,
            out_tok: 0,
            started: std::time::Instant::now(),
        })
    }

    fn transcript_path(&self) -> PathBuf {
        self.dir.join("transcript.json")
    }

    fn save(&self) -> Result<()> {
        let path = self.transcript_path();
        std::fs::write(&path, serde_json::to_string_pretty(&json!({ "items": self.items }))?);
        Ok(())
    }

    fn push(&mut self, item: Value) {
        self.items.push(item);
    }

    fn append_meter(&mut self, line: &str) {
        // 计量行作为轻量 user 消息进入上下文(与 Freehand 让模型看到计量行的效果一致)
        self.push(json!({
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": format!("[meter] {}", line)}]
        }));
    }

    fn ctx_tokens(&self) -> u64 {
        let s = serde_json::to_string(&self.items).unwrap_or_default();
        approx_tokens(&s)
    }
}

// ---------------- bash 工具执行 ----------------
async fn run_bash(bash: &str, command: &str, timeout_s: u64) -> String {
    use tokio::process::Command;
    let child = Command::new(bash)
        .arg("-lc")
        .arg(command)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return format!("bash: spawn failed: {}", e),
    };
    let res = tokio::time::timeout(std::time::Duration::from_secs(timeout_s), child.wait_with_output()).await;
    match res {
        Err(_) => format!(
            "bash: TIMEOUT after {}s — the process group was killed. For a long job: nohup CMD > LOG 2>&1 & then read LOG later.",
            timeout_s
        ),
        Ok(Err(e)) => format!("bash: wait failed: {}", e),
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            let code = out.status.code().unwrap_or(-1);
            if text.trim().is_empty() {
                format!("[exit code: {}]", code)
            } else {
                format!("{}\n[exit code: {}]", text.trim_end(), code)
            }
        }
    }
}

// ---------------- 上下文压缩钩子(规则版, 与 llm-compactor TS 包同语义) ----------------
// 触发: 上下文 tokens ≥ 85% × min(各家 window) − 4K reserve
// 动作: 保护末 3 轮; 老轮的 tool 结果掐头(200)去尾(600), 中段省略; 错误行永不丢(尾部必含)
const COMPACT_HEAD_CHARS: usize = 200;
const COMPACT_TAIL_CHARS: usize = 600;
const COMPACT_PROTECT_TURNS: usize = 3;
const COMPACT_RESERVE: u64 = 4096;

fn compact_context(sess: &mut Session, min_window: u64) {
    let budget = (min_window as f64 * 0.85) as i64 - COMPACT_RESERVE as i64;
    let now = approx_tokens(&serde_json::to_string(&sess.items).unwrap_or_default()) as i64;
    if now < budget {
        return; // 未到硬阈值
    }
    // 轮次划分: user 开新轮
    let n = sess.items.len();
    let mut starts = vec![0usize];
    for (i, it) in sess.items.iter().enumerate() {
        if it["type"].as_str() == Some("message")
            && it["role"].as_str() == Some("user")
            && !it["content"].to_string().contains("[meter]")
        {
            starts.push(i);
        }
    }
    let last_turn = starts.len() - 1;
    let _ = last_turn;
    // 不做条数早退: 5 条消息里也可能藏巨型工具输出, 由保护扫描+compressible 空兜底决定
    // 保护: 从尾部往前累计 ≤30% tokens 的原始内容(至少 4 条; 最多 24 条)
    // (单任务多轮工具循环全在一轮里, 按字节预算保护才能放行真正的膨胀源)
    let mut acc = 0i64;
    let mut protect_from = n;
    for i in (0..n).rev() {
        acc += approx_tokens(&serde_json::to_string(&sess.items[i]).unwrap_or_default()) as i64;
        if (acc * 10 >= now * 3 && n - i >= 4) || n - i >= 24 {
            protect_from = i;
            break;
        }
    }
    let mut compressible = vec![false; n];
    for i in 0..protect_from.min(n) {
        compressible[i] = true;
    }
    // 尾部保护区内的"巨型已消费工具输出"(单条 ≥25% 总量)强制可压:
    // 尾部 600 字符保留, 模型仍能引用关键结果, 但不再淹没上下文
    for i in protect_from..n {
        if sess.items[i]["type"].as_str() == Some("function_call_output") {
            let t = approx_tokens(&serde_json::to_string(&sess.items[i]).unwrap_or_default()) as i64;
            if t * 4 >= now {
                compressible[i] = true;
            }
        }
    }
    if !compressible.iter().any(|&x| x) {
        return;
    }

    // 压缩执行: 掐头去尾 + 信号行抽取(错误/路径, 与 llm-compactor TS 包同语义)
    let mut extracted: Vec<String> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    for i in 0..n {
        if !compressible[i] {
            continue;
        }
        let it = &mut sess.items[i];
        if it["type"].as_str() == Some("function_call_output") {
            if let Some(out) = it["output"].as_str().map(|s| s.to_string()) {
                let chars = out.chars().count();
                if chars > COMPACT_HEAD_CHARS + COMPACT_TAIL_CHARS + 40 {
                    // 中段信号行抽取(错误行永不丢: 被删的中段里扫 Error/失败/路径)
                    let middle: String = out.chars().skip(COMPACT_HEAD_CHARS).take(chars - COMPACT_HEAD_CHARS - COMPACT_TAIL_CHARS).collect();
                    for line in middle.lines() {
                        let ll = line.trim();
                        if ll.len() >= 8 && ll.len() <= 300 {
                            let low = ll.to_lowercase();
                            if low.contains("error") || low.contains("failed") || low.contains("失败") || low.contains("错误") || low.contains("exception") || low.contains("panic") {
                                if extracted.len() < 10 {
                                    extracted.push(format!("[error] {}", ll));
                                }
                            }
                            if (low.contains("c:/") || low.contains("/") && low.contains('.')) && paths.len() < 10 && !paths.iter().any(|p| p.contains(ll.split_whitespace().last().unwrap_or(""))) {
                                if let Some(last) = ll.split_whitespace().last() {
                                    if last.contains('/') || last.contains('\\') {
                                        paths.push(format!("[path] {}", last.trim_matches(|c| c == ',' || c == '.' || c == ')')));
                                    }
                                }
                            }
                        }
                    }
                    let head: String = out.chars().take(COMPACT_HEAD_CHARS).collect();
                    let tail: String = out.chars().skip(chars - COMPACT_TAIL_CHARS).collect();
                    let removed = chars - COMPACT_HEAD_CHARS - COMPACT_TAIL_CHARS;
                    let mut new_out = format!("{}\n[…省略 {} 字符…]\n{}", head, removed, tail);
                    if !extracted.is_empty() {
                        new_out.push_str(&format!("\n[extracted]\n{}", extracted.join("\n")));
                    }
                    it["output"] = json!(new_out);
                }
            }
        }
    }

    // 快照注入: 抽取的错误/路径固化为一条消息(保护区内, 下轮模型仍可见关键事实)
    if !extracted.is_empty() || !paths.is_empty() {
        let mut snap_lines: Vec<String> = Vec::new();
        snap_lines.extend(extracted.iter().cloned());
        snap_lines.extend(paths.iter().cloned());
        let snap_text = format!("[compactor-snapshot] 压缩前固化的关键信息:\n{}", snap_lines.join("\n"));
        let snap_item = json!({
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": snap_text}]
        });
        let pos = if !sess.items.is_empty() && sess.items[0]["role"].as_str() == Some("system") { 1 } else { 0 };
        sess.items.insert(pos, snap_item);
    }
    let after = approx_tokens(&serde_json::to_string(&sess.items).unwrap_or_default()) as i64;
    if after < now {
        eprintln!(
            "[compact] 上下文压缩: {} → {} tok (省 {})",
            now, after, now - after
        );
        sess.save().ok();
    }
}

fn sess_tokens(sess: &Session) -> u64 {
    approx_tokens(&serde_json::to_string(&sess.items).unwrap_or_default())
}

// ---------------- 升级3: LLM 滚动摘要(70% 软线; 按轮边界切, 不拆 tool 配对) ----------------
async fn summarize_old_turns(cfg: &Config, sess: &mut Session, min_window: u64) -> bool {
    let n = sess.items.len();
    let mut user_pos: Vec<usize> = Vec::new();
    for (i, it) in sess.items.iter().enumerate() {
        let c = it["content"].to_string();
        if it["type"].as_str() == Some("message")
            && it["role"].as_str() == Some("user")
            && !c.contains("[meter]")
            && !c.contains("[compactor")
            && !c.contains("[framework note]")
        {
            user_pos.push(i);
        }
    }
    if user_pos.len() < 8 {
        return false; // 轮次不足, 不摘要
    }
    let cut = user_pos[user_pos.len() - 7]; // 保留末 7 轮原始内容
    if cut < 2 {
        return false;
    }
    // 块内容(≤12K)
    let mut block = String::new();
    for it in &sess.items[..cut] {
        let s = serde_json::to_string(it).unwrap_or_default();
        block.push_str(&s);
        block.push('\n');
        if block.len() > 12_000 {
            break;
        }
    }
    // 主力 provider(排序后第一个)
    let p = match cfg.providers.first() {
        Some(p) => p.clone(),
        None => return false,
    };
    let prompt = format!(
        "Summarize this agent conversation history so a successor agent can continue the work. Reply with STRICT JSON only, no prose, no fences: {{\"summary\": \"<=200 words\", \"facts\": [\"...\"], \"decisions\": [\"...\"], \"files\": [\"...\"]}}\nHISTORY:\n{}",
        &block[..block.len().min(12_000)]
    );
    let body = json!({
        "model": p.model,
        "messages": [{"role": "user", "content": prompt}],
        "stream": false,
    });
    let client = http();
    let resp = match client
        .post(format!("{}/chat/completions", p.api_base))
        .bearer_auth(&p.api_key)
        .json(&body)
        .timeout(std::time::Duration::from_secs(180))
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return false,
    };
    if !resp.status().is_success() {
        return false;
    }
    let v: Value = match resp.json().await {
        Ok(v) => v,
        Err(_) => return false,
    };
    let raw = v["choices"][0]["message"]["content"].as_str().unwrap_or("").to_string();
    let start = raw.find('{').unwrap_or(usize::MAX);
    let end = raw.rfind('}').unwrap_or(usize::MAX);
    if start == usize::MAX || end <= start {
        return false;
    }
    let parsed: Value = match serde_json::from_str(raw[start..=end].trim()) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let summary = parsed["summary"].as_str().unwrap_or("").to_string();
    if summary.is_empty() {
        return false;
    }
    let mut lines = vec![format!("[compactor-summary] 之前对话的摘要: {}", summary)];
    if let Some(arr) = parsed["facts"].as_array() {
        let f: Vec<String> = arr.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect();
        if !f.is_empty() { lines.push(format!("关键事实: {}", f.join("; "))); }
    }
    if let Some(arr) = parsed["decisions"].as_array() {
        let d: Vec<String> = arr.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect();
        if !d.is_empty() { lines.push(format!("决定: {}", d.join("; "))); }
    }
    if let Some(arr) = parsed["files"].as_array() {
        let fl: Vec<String> = arr.iter().map(|x| x.to_string()).collect();
        if !fl.is_empty() { lines.push(format!("文件: {}", fl.join("; "))); }
    }
    let snap = json!({
        "type": "message", "role": "user",
        "content": [{"type": "input_text", "text": lines.join("\n")}]
    });
    sess.items.drain(0..cut);
    sess.items.insert(0, snap);
    sess.save().ok();
    let after = sess_tokens(sess);
    eprintln!(
        "[compact-summary] LLM 滚动摘要: 裁掉前 {} 条 → 现上下文 {} tok (窗口 {})",
        cut, after, min_window
    );
    true
}

// ---------------- 升级4: subtask 子会话工具 ----------------
fn subtask_tool_spec() -> Value {
    json!({
        "type": "function",
        "name": "subtask",
        "description": "Run a sub-task in a fresh agent session (it has bash but no subtask of its own). Use it to decompose independent sub-work and get a finished report back. Provide a fully self-contained prompt: the sub-agent knows nothing about this conversation.",
        "parameters": {
            "type": "object",
            "properties": {
                "prompt": {"type": "string", "description": "Complete self-contained instructions for the sub-agent, including exact file paths and what to report back"}
            },
            "required": ["prompt"],
            "additionalProperties": false
        }
    })
}

async fn run_subtask(prompt: &str) -> String {
    use tokio::process::Command;
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return format!("subtask: cannot locate current exe: {}", e),
    };
    let child = Command::new(exe)
        .arg("-p")
        .arg(prompt)
        .env("FREEHAND_DEPTH", "1") // 防套娃: 子会话无 subtask 工具
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return format!("subtask: spawn failed: {}", e),
    };
    let res = tokio::time::timeout(std::time::Duration::from_secs(900), child.wait_with_output()).await;
    match res {
        Err(_) => "subtask: TIMEOUT after 900s".into(),
        Ok(Err(e)) => format!("subtask: failed: {}", e),
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            let t = text.trim();
            if t.chars().count() > 8000 {
                let head: String = t.chars().take(4000).collect();
                let tail: String = t.chars().skip(t.chars().count() - 3800).collect();
                format!("{} […省略…]\n{}", head, tail)
            } else if t.is_empty() {
                "[subtask returned empty]".into()
            } else {
                t.to_string()
            }
        }
    }
}

fn agent_tools() -> Vec<Value> {
    // 升级4: FREEHAND_DEPTH=1(子会话)时不含 subtask, 防无限套娃
    let depth: u32 = std::env::var("FREEHAND_DEPTH").unwrap_or_default().parse().unwrap_or(0);
    let shell_spec = shell_tool_spec(shell_kind());
    if depth == 0 {
        vec![shell_spec, subtask_tool_spec()]
    } else {
        vec![shell_spec]
    }
}

// ---------------- Usage 与线格式 ----------------
#[derive(Default, Clone, Copy)]
struct Usage {
    in_tok: u64,
    cached: u64,
    out_tok: u64,
}

impl Usage {
    fn add(&mut self, o: &Usage) {
        self.in_tok += o.in_tok;
        self.cached += o.cached;
        self.out_tok += o.out_tok;
    }
}

// ---------------- HTTP 客户端复用(全局单例: 避免每轮 TLS 重新握手) ----------------
static HTTP_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();

fn http() -> &'static reqwest::Client {
    HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5)) // DNS/TCP 卡死 5s 快速失败
            .build()
            .expect("reqwest client build")
    })
}

async fn call_responses(p: &Provider, session: &Session) -> Result<(Vec<Value>, Usage)> {
    let body = json!({
        "model": p.model,
        "instructions": PROMPT_TEMPLATE.replace("{transcript_path}", &session.transcript_path().to_string_lossy())
                                       .replace("{image_part}", "an input_image part"),
        "input": session.items,
        "tools": agent_tools(),
        "parallel_tool_calls": false,
        "reasoning": {"effort": p.reasoning_effort},
        "store": false,
        "stream": false,
    });
    let resp = http()
        .post(format!("{}/responses", p.api_base))
        .bearer_auth(&p.api_key)
        .json(&body)
        .timeout(std::time::Duration::from_secs(600))
        .send()
        .await
        .context("LLM 请求失败")?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        bail!("HTTP {} from {}: {}", status, p.api_base, text.chars().take(400).collect::<String>());
    }
    let v: Value = serde_json::from_str(&text).with_context(|| format!("响应非 JSON: {}", text.chars().take(200).collect::<String>()))?;
    // HTTP 200 + 错误体(GLM 过载丑例): body 里带 error 字段 → 当错误处理
    if !v["error"].is_null() {
        bail!("BODY-ERROR 200 from {}: {}", p.api_base, v["error"].to_string().chars().take(300).collect::<String>());
    }
    let u = &v["usage"];
    let usage = Usage {
        in_tok: u["input_tokens"].as_u64().unwrap_or(0),
        cached: u["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
        out_tok: u["output_tokens"].as_u64().unwrap_or(0),
    };
    let output = v["output"].as_array().cloned().unwrap_or_default();
    Ok((output, usage))
}

fn config_exists() -> bool {
    config_path().map(|p| p.exists()).unwrap_or(false)
}

fn bash_tool_spec() -> Value {
    json!({
        "type": "function",
        "name": "bash",
        "description": "Run a bash command (bash -lc). Returns combined stdout+stderr and the exit code; the process group is killed after timeout_s seconds. For a job that should keep running, start it detached and log to a file: nohup CMD > LOG 2>&1 &  then read LOG later.",
        "parameters": {
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "timeout_s": {"type": "integer", "description": "seconds before the command is killed"}
            },
            "required": ["command"],
            "additionalProperties": false
        }
    })
}

// Chat Completions 线格式: transcript items → messages
fn items_to_messages(items: &[Value]) -> Vec<Value> {
    let mut msgs = Vec::new();
    for it in items {
        let t = it["type"].as_str().unwrap_or("");
        match t {
            "message" => {
                let role = it["role"].as_str().unwrap_or("user");
                let mut text = String::new();
                if let Some(arr) = it["content"].as_array() {
                    for c in arr {
                        if let Some(x) = c["text"].as_str() { text.push_str(x); }
                    }
                }
                msgs.push(json!({"role": role, "content": text}));
            }
            "function_call" => {
                msgs.push(json!({
                    "role": "assistant", "content": null,
                    "tool_calls": [{"id": it["call_id"], "type": "function",
                        "function": {"name": it["name"], "arguments": it["arguments"]}}]
                }));
            }
            "function_call_output" => {
                msgs.push(json!({"role": "tool", "tool_call_id": it["call_id"], "content": it["output"]}));
            }
            _ => {} // reasoning 不外发(桥接后端不需要)
        }
    }
    msgs
}

async fn call_chat(p: &Provider, session: &Session) -> Result<(Vec<Value>, Usage)> {
    let messages = items_to_messages(&session.items);
    let tools: Vec<Value> = agent_tools()
        .into_iter()
        .map(|t| {
            json!({
                "type": "function",
                "function": {"name": t["name"], "description": t["description"], "parameters": t["parameters"]}
            })
        })
        .collect();
    let body = json!({
        "model": p.model,
        "messages": messages,
        "tools": tools,
        "tool_choice": "auto",
        "stream": false,
    });
    let resp = http()
        .post(format!("{}/chat/completions", p.api_base))
        .bearer_auth(&p.api_key)
        .json(&body)
        .timeout(std::time::Duration::from_secs(600))
        .send()
        .await
        .context("LLM 请求失败")?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        bail!("HTTP {} from {}: {}", status, p.api_base, text.chars().take(400).collect::<String>());
    }
    let v: Value = serde_json::from_str(&text).with_context(|| format!("响应非 JSON: {}", text.chars().take(200).collect::<String>()))?;
    // HTTP 200 + 错误体(GLM 过载丑例): body 里带 error 字段 → 当错误处理
    if !v["error"].is_null() {
        bail!("BODY-ERROR 200 from {}: {}", p.api_base, v["error"].to_string().chars().take(300).collect::<String>());
    }
    let u = &v["usage"];
    let usage = Usage {
        in_tok: u["prompt_tokens"].as_u64().unwrap_or(0),
        cached: u["prompt_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
        out_tok: u["completion_tokens"].as_u64().unwrap_or(0),
    };
    let msg = &v["choices"][0]["message"];
    let mut new_items = Vec::new();
    let content_text = msg["content"].as_str().unwrap_or("");
    if !content_text.is_empty() {
        new_items.push(json!({
            "type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": content_text}]
        }));
    }
    if let Some(tcs) = msg["tool_calls"].as_array() {
        for tc in tcs {
            let call_id = tc["id"].as_str().unwrap_or("call_0").to_string();
            let name = tc["function"]["name"].as_str().unwrap_or("bash").to_string();
            let args = tc["function"]["arguments"].as_str().unwrap_or("{}").to_string();
            new_items.push(json!({"type": "function_call", "call_id": call_id, "name": name, "arguments": args}));
        }
    }
    Ok((new_items, usage))
}

// ---------------- 分流调用: 优先级池逐家尝试 + 类别感知重试 ----------------
async fn call_model_routed(
    cfg: &Config,
    sess: &Session,
    state: &mut RouterState,
) -> Result<(Vec<Value>, Usage, String)> {
    let providers = &cfg.providers; // 已按 priority 升序
    let mut last_err = String::new();

    for (rank, p) in providers.iter().enumerate() {
        // 门 1: 冷却/预算
        if !state.available(p) {
            eprintln!("[route] {} 跳过(冷却中或预算尽)", p.name);
            continue;
        }
        // 同一家: 最多 3 次尝试(1 + 2 重试), 仅 Retry 类才重试
        for attempt in 0..3u32 {
            let r = match p.style {
                ApiStyle::Responses => call_responses(p, sess).await,
                ApiStyle::Chat => call_chat(p, sess).await,
            };
            match r {
                Ok((items, usage)) => {
                    state.consume(p);
                    if rank > 0 || attempt > 0 {
                        eprintln!("[route] {} 成功(第{}选择, 第{}次尝试)", p.name, rank + 1, attempt + 1);
                    }
                    return Ok((items, usage, p.name.clone()));
                }
                Err(e) => {
                    let msg = format!("{}", e);
                    // 分类: BODY-ERROR 200 → 过载重试; HTTP xxx → 看状态码; 网络错 → 重试后切
                    let class = if let Some(rest) = msg.strip_prefix("HTTP ") {
                        let code: u16 = rest.split(|c: char| !c.is_ascii_digit()).next().and_then(|s| s.parse().ok()).unwrap_or(500);
                        classify_status(code, &msg)
                    } else {
                        ErrClass::Retry // BODY-ERROR 200(过载)/网络错误 → 可重试
                    };
                    last_err = msg.chars().take(160).collect();
                    match class {
                        ErrClass::Retry if attempt < 2 => {
                            let wait = 2u64.pow(attempt) * 1000; // 2s / 4s
                            eprintln!("[route] {} 第{}次失败, {}ms 后重试: {}", p.name, attempt + 1, wait, last_err);
                            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                        }
                        ErrClass::Retry => {
                            eprintln!("[route] {} 重试耗尽, 切下一家: {}", p.name, last_err);
                            state.cool_down(p, cooldown_secs(429));
                            break;
                        }
                        ErrClass::Switch => {
                            eprintln!("[route] {} 不可重试错误, 冷却后切换: {}", p.name, last_err);
                            // 从消息里抠状态码定冷却时长
                            let code = msg.strip_prefix("HTTP ").and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next()).and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
                            state.cool_down(p, cooldown_secs(code));
                            break;
                        }
                    }
                }
            }
        }
    }
    bail!("所有 LLM 供应商均不可用; 最后错误: {}", last_err)
}

// ---------------- 一轮: 调模型→消化→执行工具→循环 ----------------
struct TurnOutcome {
    status: String, // done | max_turns | error
    reply: String,
    calls: u32,
    provider: String,
}

async fn run_loop(cfg: &Config, sess: &mut Session, state: &mut RouterState, max_turns: u64, headless: bool) -> TurnOutcome {
    let kind = shell_kind();
    let program = match kind {
        ShellKind::Bash => resolve_bash(&cfg.bash_path),
        ShellKind::PowerShell => "powershell".to_string(),
    };
    let start_turn = sess.turn;
    let mut calls_total = 0u32;
    let mut last_provider = String::new();
    loop {
        if sess.turn - start_turn >= max_turns {
            return TurnOutcome { status: "max_turns".into(), reply: format!("max_turns={} reached", max_turns), calls: calls_total, provider: last_provider };
        }
        sess.turn += 1;
        sess.save().ok();

        // M4 钩子: 上下文压缩(硬阈值 85% × 最小窗口)
        let min_window = cfg.providers.iter().map(|p| p.window_tokens).min().unwrap_or(131_072);
        compact_context(sess, min_window);

        // 升级3: LLM 滚动摘要(70% 软线触发; 失败静默回退纯截断)
        if sess_tokens(sess) as f64 >= min_window as f64 * 0.70 {
            let _ = summarize_old_turns(cfg, sess, min_window).await;
        }

        // 升级1: git 自动检查点(每 2 轮)
        git_checkpoint(sess.turn, headless);

        let (out_items, usage, prov_name) = match call_model_routed(cfg, sess, state).await {
            Ok(r) => r,
            Err(e) => {
                return TurnOutcome { status: "error".into(), reply: format!("{}", e), calls: calls_total, provider: last_provider };
            }
        };
        last_provider = prov_name;
        sess.in_tok += usage.in_tok;
        sess.cached_tok += usage.cached;
        sess.out_tok += usage.out_tok;

        // 消化输出: 收集 function_call 与 assistant 文本; reasoning 原样保留入 transcript
        let mut new_items = Vec::new();
        let mut pending_calls: Vec<(String, String, String)> = Vec::new(); // call_id, name, arguments
        let mut reply = String::new();
        for it in out_items {
            let t = it["type"].as_str().unwrap_or("").to_string();
            match t.as_str() {
                "function_call" => {
                    pending_calls.push((
                        it["call_id"].as_str().unwrap_or("").to_string(),
                        it["name"].as_str().unwrap_or("").to_string(),
                        it["arguments"].as_str().unwrap_or("{}").to_string(),
                    ));
                }
                "message" => {
                    let mut txt = String::new();
                    if let Some(arr) = it["content"].as_array() {
                        for c in arr {
                            if let Some(s) = c["text"].as_str() {
                                txt.push_str(s);
                            }
                        }
                    }
                    if !txt.is_empty() {
                        reply.push_str(&txt);
                    }
                }
                _ => {}
            }
            new_items.push(it);
        }
        for it in new_items {
            sess.push(it);
        }
        calls_total += pending_calls.len() as u32;

        // 计量行(近似 token; 成本暂不折算)
        let elapsed = sess.started.elapsed().as_secs();
        let meter = format!(
            "turn {} | ctx ~{} tok (approx) | in {} (cached {}) | out {} | cost n/a | elapsed {}s",
            sess.turn, sess.ctx_tokens(), sess.in_tok, sess.cached_tok, sess.out_tok, elapsed
        );
        if headless {
            eprintln!("[{}] {}", sess.turn, meter);
        }
        sess.append_meter(&meter);
        sess.save().ok();

        if pending_calls.is_empty() {
            return TurnOutcome { status: "done".into(), reply, calls: calls_total, provider: last_provider };
        }

        // 执行 bash / subtask 工具调用
        for (call_id, name, arguments) in pending_calls {
            if name != "shell" && name != "bash" && name != "subtask" {
                let out = format!("{}: unknown tool; nothing was run", name);
                sess.push(json!({"type": "function_call_output", "call_id": call_id, "output": out}));
                continue;
            }
            let parsed: Value = match serde_json::from_str(&arguments) {
                Ok(v) => v,
                Err(e) => {
                    sess.push(json!({"type": "function_call_output", "call_id": call_id,
                        "output": format!("{}: arguments must be a JSON object; nothing was run ({})", name, e)}));
                    continue;
                }
            };
            let out = if name == "subtask" {
                let prompt = parsed["prompt"].as_str().unwrap_or("").to_string();
                if prompt.is_empty() {
                    "subtask: prompt is required; nothing was run".to_string()
                } else {
                    if headless {
                        eprintln!("[tool] subtask → 启动子会话(独立上下文执行)");
                    }
                    run_subtask(&prompt).await
                }
            } else {
                let command = parsed["command"].as_str().unwrap_or("").to_string();
                let timeout_s = parsed["timeout_s"].as_u64().unwrap_or(cfg.timeout_s).max(1);
                let o = run_shell(kind, &program, &command, timeout_s).await;
                if headless {
                    eprintln!("[tool] shell({:?}) → {} chars", kind, o.len());
                }
                o
            };
            sess.push(json!({"type": "function_call_output", "call_id": call_id, "output": out}));
        }
        sess.save().ok();
    }
}

// ---------------- CLI ----------------
#[derive(Parser)]
#[command(name = "freehand-rs", version, about = "Freehand-style minimal agent harness (Rust) — 内置 LLM 分流")]
struct Args {
    /// 无头模式: 直接执行任务后退出
    #[arg(short = 'p')]
    prompt: Option<String>,

    /// 续接最近一次会话
    #[arg(short = 'c')]
    resume: bool,
}

#[tokio::main]
async fn main() {
    fix_console_cp();
    let args = Args::parse();

    let mut cfg = if config_exists() {
        match load_config() {
            Ok(c) => {
                eprintln!("[config] 已加载 {}", config_path().unwrap_or_default().display());
                c
            }
            Err(e) => {
                eprintln!("[config] 配置解析失败, 使用内置免费档: {}", e);
                Config {
                    providers: builtin_providers(),
                    max_turns: 10_000_000_000,
                    timeout_s: 120,
                    bash_path: detect_bash_explicit(),
                }
            }
        }
    } else {
        Config {
            providers: builtin_providers(),
            max_turns: 10_000_000_000,
            timeout_s: 120,
            bash_path: detect_bash_explicit(),
        }
    };

    // 升级5: 无论 config/builtin 哪条路径, 强模型档统一注入(存在 STRONG_* 环境变量即生效)
    if let Some(sp) = strong_provider() {
        if !cfg.providers.iter().any(|p| p.name == sp.name) {
            cfg.providers.push(sp);
            cfg.providers.sort_by_key(|p| p.priority);
        }
    }

    // 分流池预览
    let mut state = RouterState::load();
    let mut pool: Vec<String> = Vec::new();
    for p in &cfg.providers {
        let tag = if state.available(p) { "✓" } else { "⏸" };
        let budget = if p.daily_budget > 0 {
            format!(", 预算 {}/{}", state.used.get(&p.name).copied().unwrap_or(0), p.daily_budget)
        } else {
            String::new()
        };
        pool.push(format!("{} {}({}{})", tag, p.name, p.model, budget));
    }
    eprintln!("[route] 分流池: {}", pool.join(" → "));

    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let mut sess = match Session::new(&home, args.resume) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("会话初始化失败: {}", e);
            std::process::exit(1);
        }
    };

    if let Some(prompt) = args.prompt {
        // 无头模式
        sess.push(json!({
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": prompt}]
        }));
        // 升级2: 计划文件模式——多步任务强制先写 plan.md 并逐项推进
        sess.push(json!({
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "[framework note] If this task involves multiple steps, FIRST create plan.md listing every step, then work through them one by one — updating plan.md (mark done items) as you go. The task is only complete when every plan item is done. Simple single-step tasks may skip this."}]
        }));
        sess.save().ok();
        let outcome = run_loop(&cfg, &mut sess, &mut state, cfg.max_turns, true).await;
        println!("{}", outcome.reply);
        if outcome.status != "done" {
            std::process::exit(1);
        }
    } else {
        // 交互模式: 循环读入, exit/quit 退出
        eprintln!("[chat] 交互模式: 输入任务后回车; exit 退出; 每轮自动选路");
        loop {
            print!("> ");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let t = line.trim().to_string();
            if t.is_empty() {
                continue;
            }
            if t == "exit" || t == "quit" {
                break;
            }
            sess.push(json!({
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": t}]
            }));
            sess.save().ok();
            let outcome = run_loop(&cfg, &mut sess, &mut state, cfg.max_turns, false).await;
            if outcome.status == "error" {
                println!("[错误] {}", outcome.reply);
            } else {
                println!("{}", outcome.reply);
            }
        }
    }
}
