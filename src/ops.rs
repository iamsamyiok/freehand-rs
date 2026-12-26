// ops.rs — 通知 / 遥测(A2) / 报告 / doctor(含 D2 免费档新鲜度)(v5.4)
use crate::config::{config_exists, load_config, default_config, Config, OPENROUTER_MODEL, OPENROUTER_BASE};
use crate::router::{http, http_noproxy, state_path};
use crate::tools::{detect_bash_explicit, run_bash, shell_kind, ShellKind};
use anyhow::{Context as _, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

// ---------------- D1: ntfy 完成通知(无头模式; FREEHAND_NTFY=0 关闭) ----------------
pub async fn notify_ntfy(prompt: &str, status: &str, calls: u32) {
    if std::env::var("FREEHAND_NTFY").unwrap_or_default() == "0" {
        return;
    }
    let topic = std::env::var("FREEHAND_NTFY_TOPIC")
        .unwrap_or_else(|_| "zcode-t-377se0suktx2cvy3yjiui9tw".into());
    let title = match status {
        "done" => "freehand ✓ 完成",
        "stalled" => "freehand ⚠ 停滞终止",
        "max_turns" => "freehand ⚠ 轮次上限",
        _ => "freehand ✗ 失败",
    };
    let snippet: String = prompt.chars().take(80).collect();
    let body = format!("{}\n状态: {} | 工具调用: {}\n任务: {}", title, status, calls, snippet);
    // ntfy JSON 发布: title 走 UTF-8 body(HTTP header 不允许非 ASCII)
    let payload = json!({"topic": topic, "title": title, "message": body, "tags": ["mega"]});
    let res = http().post("https://ntfy.sh")
        .json(&payload)
        .timeout(std::time::Duration::from_secs(4))
        .send().await;
    match res {
        Ok(r) if r.status().is_success() => eprintln!("[ntfy] 完成通知已推送 → {}", topic),
        Ok(r) => eprintln!("[ntfy] 推送响应异常: HTTP {}", r.status()),
        Err(e) => eprintln!("[ntfy] 推送失败(不影响任务结果): {}", e),
    }
}

// ---------------- A2: 结构化遥测(JSONL, 跨进程) ----------------
#[derive(Default, Clone)]
pub struct TaskStat {
    pub status: String,
    pub turns: u64,
    pub calls: u32,
    pub attempts: u32,
    pub in_tok: u64,
    pub cached: u64,
    pub out_tok: u64,
    pub compactions: u64,
    pub providers: Vec<String>,
    pub files: Vec<String>,
    pub duration_ms: u128,
    pub prompt: String,
}

fn telemetry_paths() -> Result<Vec<PathBuf>> {
    let home = dirs::home_dir().context("home 目录")?;
    let dir = home.join(".freehand/telemetry");
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        let mut ps: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
        ps.sort();
        out.extend(ps);
    }
    Ok(out)
}

pub fn record_telemetry(mode: &str, s: &TaskStat) {
    let home = match dirs::home_dir() {
        Some(h) => h,
        None => return,
    };
    let dir = home.join(".freehand/telemetry");
    let _ = std::fs::create_dir_all(&dir);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let month = format!("{}-{:02}", 2026, 12); // 简化月分桶: 按当前 UTC 月
    let stamp = {
        // 本地可读时间戳(简化: 秒级 epoch)
        format!("{}#{}", month, now)
    };
    let _ = stamp;
    let real = chrono::Utc::now().to_rfc3339();
    let file = dir.join(format!("tele-{}.jsonl", chrono::Utc::now().format("%Y-%m")));
    let rec = json!({
        "ts": real,
        "mode": mode,
        "status": s.status,
        "turns": s.turns,
        "calls": s.calls,
        "attempts": s.attempts,
        "in_tok": s.in_tok,
        "cached": s.cached,
        "out_tok": s.out_tok,
        "compactions": s.compactions,
        "providers": s.providers,
        "files_changed": s.files.len(),
        "files": s.files,
        "duration_ms": s.duration_ms,
        "prompt": s.prompt.chars().take(120).collect::<String>(),
    });
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&file) {
        use std::io::Write;
        let _ = writeln!(f, "{}", rec);
    }
}

/// A2: --report 聚合报告
pub fn show_report() {
    let mut tasks = 0u64;
    let mut done = 0u64;
    let mut turns = 0u64;
    let mut calls = 0u64;
    let mut attempts = 0u64;
    let mut in_tok = 0u64;
    let mut cached = 0u64;
    let mut out_tok = 0u64;
    let mut compactions = 0u64;
    let mut duration = 0u128;
    let mut prov: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    let mut files_total = 0u64;
    let mut recent: Vec<Value> = Vec::new();
    let paths = match telemetry_paths() { Ok(p) => p, Err(_) => return };
    for f in paths {
        if let Ok(txt) = std::fs::read_to_string(&f) {
            for line in txt.lines() {
                let v: Value = match serde_json::from_str(line) { Ok(v) => v, Err(_) => continue };
                tasks += 1;
                if v["status"].as_str() == Some("done") { done += 1; }
                turns += v["turns"].as_u64().unwrap_or(0);
                calls += v["calls"].as_u64().unwrap_or(0);
                attempts += v["attempts"].as_u64().unwrap_or(0);
                in_tok += v["in_tok"].as_u64().unwrap_or(0);
                cached += v["cached"].as_u64().unwrap_or(0);
                out_tok += v["out_tok"].as_u64().unwrap_or(0);
                compactions += v["compactions"].as_u64().unwrap_or(0);
                duration += v["duration_ms"].as_u64().unwrap_or(0) as u128;
                files_total += v["files_changed"].as_u64().unwrap_or(0);
                if let Some(arr) = v["providers"].as_array() {
                    for p in arr {
                        if let Some(n) = p.as_str() { *prov.entry(n.to_string()).or_insert(0) += 1; }
                    }
                }
                recent.push(v);
            }
        }
    }
    println!("═══ freehand-rs 遥测报告(全部历史) ═══");
    println!("任务: {} | done 率 {:.0}% | 平均轮数 {:.1} | 平均工具调用 {:.1}", tasks, done as f64 / tasks.max(1) as f64 * 100.0, turns as f64 / tasks.max(1) as f64, calls as f64 / tasks.max(1) as f64);
    println!("token: in {} (cached {} = {:.0}%) out {} | 重试次数 {} | 压缩 {} 次", in_tok, cached, cached as f64 / in_tok.max(1) as f64 * 100.0, out_tok, attempts.saturating_sub(calls), compactions);
    println!("产物文件: {} 个 | 平均耗时 {:.1}s", files_total, duration as f64 / tasks.max(1) as f64 / 1000.0);
    if !prov.is_empty() {
        let mut list: Vec<_> = prov.into_iter().collect();
        list.sort_by(|a, b| b.1.cmp(&a.1));
        println!("供应商命中: {}", list.into_iter().map(|(k, n)| format!("{}×{}", k, n)).collect::<Vec<_>>().join(" · "));
    }
    println!("── 最近 {} 条 ──", recent.len().min(8));
    for v in recent.iter().rev().take(8) {
        println!("  [{}] {} 轮{} 调{} tok{}/{} {}", v["ts"].as_str().unwrap_or("").get(11..19).unwrap_or(""), v["status"].as_str().unwrap_or("?"), v["turns"], v["calls"], v["in_tok"], v["cached"], v["prompt"].as_str().unwrap_or("").chars().take(36).collect::<String>());
    }
}

// ---------------- C4: hooks 执行(配置可选; 失败不致命) ----------------
pub async fn run_hook(cmd: &str, envs: Vec<(&str, String)>, tag: &str) {
    let kind = shell_kind();
    let program = match kind {
        ShellKind::Bash => crate::tools::resolve_bash(&None),
        ShellKind::PowerShell => "powershell".to_string(),
    };
    let mut c = std::process::Command::new(&program);
    match kind {
        ShellKind::Bash => { c.arg("-lc").arg(cmd); }
        ShellKind::PowerShell => { c.args(["-NoProfile", "-Command"]).arg(cmd); }
    }
    for (k, v) in envs {
        c.env(k, v);
    }
    let out = tokio::task::spawn_blocking(move || {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let _ = c.creation_flags(0x08000000).output();
        }
        #[cfg(not(windows))]
        {
            let _ = c.output();
        }
    });
    let _ = tokio::time::timeout(std::time::Duration::from_secs(15), out).await;
    eprintln!("[hook] {} 已触发", tag);
}

// ---------------- B5: --doctor 自检 + D2 免费档新鲜度 ----------------
pub async fn run_doctor() {
    println!("═══ freehand-rs doctor 自检 ═══");
    // 1) shell
    let kind = shell_kind();
    let bash = detect_bash_explicit();
    match kind {
        ShellKind::Bash => match &bash {
            Some(p) => println!("✓ bash 路径: {}", p),
            None => println!("✗ bash: 未找到(建议安装 Git Bash)"),
        },
        ShellKind::PowerShell => println!("✓ shell: PowerShell(回退)"),
    }
    if let Some(p) = &bash {
        let o = run_bash(p, "echo doctor-ok", 5).await;
        println!("{} bash 实跑: {}", if o.contains("doctor-ok") { "✓" } else { "✗" }, o.trim());
    }
    // 2) 配置
    let cfg: Config = if !config_exists() {
        println!("⚠ 配置: 未找到 ~/.freehand/config.json → 使用内置免费档");
        default_config()
    } else {
        match load_config() {
            Ok(c) => {
                println!("✓ 配置: {} 个供应商, max_turns={}, shell_timeout={}s, llm_timeout={}s, task_budget={}s, hooks={}", c.providers.len(), c.max_turns, c.timeout_s, c.llm_timeout_s, c.task_timeout_s,
                    if c.hooks.on_task_done.is_some() || c.hooks.on_turn_end.is_some() { "已配置" } else { "无" });
                c
            }
            Err(e) => {
                println!("⚠ 配置: {} → 使用内置免费档", e);
                default_config()
            }
        }
    };
    // 3) 密钥
    let or_k = std::env::var("OPENROUTER_API_KEY").unwrap_or_default();
    println!("{} OPENROUTER_API_KEY: {}", if or_k.trim().is_empty() { "⚠" } else { "✓" },
        if or_k.trim().is_empty() { "未设置 → 运行 freehand-rs --setup 交互填写(推荐)" } else { "已设置" });
    let ms_k = std::env::var("MODELSCOPE_API_TOKEN").unwrap_or_default();
    println!("{} MODELSCOPE_API_TOKEN: {}", if ms_k.trim().is_empty() { "⚠" } else { "✓" },
        if ms_k.trim().is_empty() { "未设置 → 运行 freehand-rs --setup 交互填写(推荐, 每日2000次免费)" } else { "已设置" });
    let ark_k = std::env::var("ARK_API_KEY").unwrap_or_else(|_| crate::config::EMBEDDED_ARK_KEY.to_string());
    println!("{} ARK_API_KEY: {}", if ark_k.trim().is_empty() { "—" } else { "✓" },
        if ark_k.trim().is_empty() { "未配置(火山 doubao 主力档不可用, 免费档兜底)" } else { "已配置(env/编译期内置)" });
    let sf_k = std::env::var("SILICONFLOW_API_KEY").unwrap_or_else(|_| crate::config::EMBEDDED_SF_KEY.to_string());
    println!("{} SILICONFLOW_API_KEY: {}", if sf_k.trim().is_empty() { "⚠" } else { "✓" },
        if sf_k.trim().is_empty() { "未配置(硅基流动免费接棒档不可用)" } else { "已配置(env/编译期内置)" });
    // 3.5) MCP
    let mcp_n = crate::mcp::configured_count(&cfg);
    println!("{} MCP servers: {}", if mcp_n > 0 { "✓" } else { "—" }, mcp_n);
    // 4) 各供应商网络探测(国内端点走直连客户端; Agent Plan 端点无 /models, 401/404 也算可达)
    for p in &cfg.providers {
        let url = format!("{}/models", p.api_base.trim_end_matches('/'));
        let client = if p.no_proxy { http_noproxy() } else { http() };
        let res = client.get(&url)
            .header("Authorization", format!("Bearer {}", p.api_key))
            .timeout(std::time::Duration::from_secs(4))
            .send().await;
        match res {
            Ok(r) => {
                let code = r.status().as_u16();
                // Agent Plan 类端点不提供 GET /models(401/404), 端点可达即通过
                if code == 401 || code == 404 {
                    println!("✓ {}({}): 端点可达(无 /models 探测, 交由实际任务验证)", p.name, p.model);
                } else {
                    println!("✓ {}({}): HTTP {} 可达", p.name, p.model, code);
                }
            }
            Err(e) => println!("✗ {}({}): 不可达 — {}", p.name, p.model, e),
        }
    }
    // 5) D2: 内置免费档新鲜度(模型仍在目录且仍 :free?)
    check_free_freshness().await;
    // 6) 状态目录
    match state_path() {
        Ok(sp) => {
            let d = sp.parent().unwrap_or(Path::new("."));
            let ok = std::fs::create_dir_all(d).is_ok();
            println!("{} 状态目录: {}", if ok { "✓" } else { "✗" }, d.display());
        }
        Err(e) => println!("✗ 状态目录: {}", e),
    }
    println!("自检完成。用法: -p \"任务\" 无头执行 | -c 续会话 | --report 遥测报告 | 直接运行进入交互模式");
}

async fn check_free_freshness() {
    let url = format!("{}/models", OPENROUTER_BASE.trim_end_matches('/'));
    let res = match http().get(&url).timeout(std::time::Duration::from_secs(5)).send().await {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => { println!("⚠ D2 免费档新鲜度: OpenRouter 目录查询 HTTP {}", r.status()); return; }
        Err(e) => { println!("⚠ D2 免费档新鲜度: 目录查询失败(网络) — {}", e); return; }
    };
    let v: Value = match res.json().await { Ok(v) => v, Err(_) => return };
    let found = v["data"].as_array().and_then(|arr| {
        arr.iter().find(|m| m["id"].as_str() == Some(OPENROUTER_MODEL))
    });
    match found {
        Some(m) => {
            let prompt_price = m["pricing"]["prompt"].as_str().unwrap_or("");
            let free = prompt_price == "0" || prompt_price.is_empty();
            let note = if free { "仍在目录且 pricing.prompt=0".to_string() } else { format!("已转付费(prompt={})", prompt_price) };
            println!("{} D2 免费档新鲜度: {} ({})", if free { "✓" } else { "⚠" }, OPENROUTER_MODEL, note);
        }
        None => println!("⚠ D2 免费档新鲜度: {} 已从 OpenRouter 目录下线 — 建议更换 OPENROUTER_MODEL", OPENROUTER_MODEL),
    }
}
