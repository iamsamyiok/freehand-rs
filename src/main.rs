// freehand-rs v0.6.5(内部代号 v5.13) — Rust 极简 agent harness(单工具哲学 + 模型自管上下文)
// v5.13: 取消/墙钟预算全链路抢占(LLM 调用+工具内 select) / 每任务工作目录 / 用法错误退出码 4
// v5.9: meter 行带 provider 名 / /set 编辑当前值语义 / 向导去重
// v5.8: 火山 doubao 内置主力档 / /set show|reset 子命令 / doctor ARK 体检行 / 死代码清理
// v5.3: 输出截断 / 停滞检测 / ntfy / --doctor / 缓存三源
// v5.4: B1 模块化(config/session/router/tools/ops) | C1 read/write/edit_file | C2 grep
//       A1 语义压缩(write/edit arguments 瘦身) | A3 路由成功率自学习 | A5 subtask 并行
//       A2 遥测 JSONL + --report | C3 产物清单 | C4 hooks | C5 --skills 注入 | D2 免费档新鲜度
// 用法: -p "任务" 无头 / -c 续会话 / --doctor 自检 / --report 遥测报告 / --skills <目录> 注入技能
//       ctl submit|status|tail|wait|list|cancel|heartbeat|up|down — agent 控制面(常驻 daemon + 任务队列)

mod config;
mod ctl;
mod daemon;
mod events;
mod mcp;
mod mcpserver;
mod ops;
mod router;
mod serve;
mod session;
mod tools;

use clap::Parser;
use config::Config;
use router::{call_model_routed, RouterState};
use serde_json::{json, Value};
use session::{sess_tokens, Session};
use std::io::Write;
use std::path::PathBuf;
use tools::{resolve_bash, run_grep, run_read_file, run_edit_file, run_write_file, run_shell, run_subtask, truncate_output, ShellKind};

// ---------------- Windows 控制台 UTF-8(中文输入输出) ----------------
/// v5.6 小白友好: keys.env 自动加载(exe 目录 → ~/.freehand/keys.env; 不覆盖真实环境变量)
/// reload=true(daemon 每任务): 只刷新"当初由本函数从文件载入"的那些 key, 真实环境变量仍然优先
fn load_keys_env(reload: bool) {
    static KEYS_FROM_FILE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();
    let managed = KEYS_FROM_FILE.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            paths.push(d.join("keys.env"));
        }
    }
    if let Some(home) = dirs::home_dir() {
        paths.push(home.join(".freehand/keys.env"));
    }
    for p in paths {
        if let Ok(txt) = std::fs::read_to_string(&p) {
            let mut loaded = 0usize;
            for line in txt.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') { continue; }
                if let Some((k, v)) = line.split_once('=') {
                    let k = k.trim();
                    let v = v.trim().trim_matches(|c| c == '"' || c == char::from(39));
                    let from_file_before = managed.lock().unwrap().contains(k);
                    let may_set = !k.is_empty() && !v.is_empty() && if reload { from_file_before } else { std::env::var(k).is_err() };
                    if may_set {
                        std::env::set_var(k, v);
                        managed.lock().unwrap().insert(k.to_string());
                        loaded += 1;
                    }
                }
            }
            if loaded > 0 && !reload {
                eprintln!("[keys] 已从 {} 加载 {} 个密钥", p.display(), loaded);
            }
        }
    }
}

/// v5.11 小白友好: --setup 分步向导 — 注册图文引导 + 写入即真实测通 + 失败换渠道
async fn run_setup() {
    println!("═══ freehand-rs 配置向导 ═══");
    let keys_path = dirs::home_dir().map(|h| h.join(".freehand").join("keys.env"));
    if let Some(p) = &keys_path {
        println!("密钥将写入: {} (纯文本, 请勿外传、勿提交到任何仓库)", p.display());
    }
    println!("没有 Key 也没关系——选「带我去申请」, 全程免费, 会复制粘贴就能配好。\n");
    let mode = ask("\n你有 AI 平台的 API Key 吗? [1=有, 直接填  2=没有, 带我去申请(推荐)  3=跳过, 先用演示模式]: ");
    if mode == "3" || mode.is_empty() && false {
        println!("\n演示模式: 未配置 Key 时程序自动进入模拟输出, 可先体验完整流程。");
        println!("随时回来配置: freehand-rs --setup");
        return;
    }
    // 渠道表: (环境变量名, 名称, base, 测试模型, 注册图文)
    let channels: Vec<(&str, &str, &str, &str, &str)> = vec![
        ("MODELSCOPE_API_TOKEN", "魔搭 ModelScope(推荐: 国内直连, 每日 2000 次免费)",
            "https://api-inference.modelscope.cn/v1", "deepseek-ai/DeepSeek-V4.1-Flash-1017",
            "  1. 打开 https://modelscope.cn 并登录(手机号或支付宝扫码)\n  2. 右上角头像 → 「访问令牌」(或直接打开 modelscope.cn/my/mytoken)\n  3. 点「新建令牌」→ 复制 ms- 开头的串"),
        ("SILICONFLOW_API_KEY", "硅基流动 SiliconFlow(国内直连, 免费模型清单)",
            "https://api.siliconflow.cn/v1", "Qwen/Qwen2.5-7B-Instruct",
            "  1. 打开 https://cloud.siliconflow.cn 注册并登录\n  2. 左侧菜单「API 密钥」→「新建 API 密钥」\n  3. 复制 pk- 开头的串"),
        ("OPENROUTER_API_KEY", "OpenRouter(海量免费模型, 需能访问国际网络)",
            "https://openrouter.ai/api/v1", "nvidia/nemotron-3-ultra-550b-a55b:free",
            "  1. 打开 https://openrouter.ai 注册(谷歌账号或邮箱)\n  2. 打开 https://openrouter.ai/keys → 点「Create Key」\n  3. 复制 sk-or-v1- 开头的串"),
    ];
    let mut verified: Option<(String, String)> = None;
    'outer: loop {
        let choice = ask("\n选免费渠道 [1=魔搭(推荐)  2=硅基流动  3=OpenRouter]: ");
        let idx = match choice.as_str() { "2" => 1, "3" => 2, _ => 0 };
        let (env_name, cname, base, model, guide) = channels[idx];
        println!("\n── {} · 注册三步 ──\n{}", cname, guide);
        let key = ask("\n粘贴 API Key (直接回车=换一个渠道): ");
        if key.is_empty() { continue; }
        println!("正在真实测通(发一条你好, 约 10 秒)…");
        match verify_key(base, model, &key).await {
            Ok(ms) => {
                println!("✓ 连通成功: {} 响应 {} ms — Key 有效, 可放心使用!", model, ms);
                verified = Some((env_name.to_string(), key));
                break 'outer;
            }
            Err(e) => {
                println!("✗ 测通失败: {}", e);
                let act = ask("  接下来 [r=重试(重新粘贴)  c=换一个渠道  q=先跳过]: ");
                if act == "q" { break 'outer; }
                continue; // r 或其他输入都回到粘贴环节(同一渠道)
            }
        }
    }
    match verified {
        None => {
            println!("\n未配置 Key — 演示模式可用, 随时回来: freehand-rs --setup");
        }
        Some((env_name, key)) => {
            // 合并写 keys.env: 保留既有其它行, 只更新本次渠道的行
            let mut lines: Vec<String> = keys_path.as_ref()
                .filter(|p| p.exists())
                .and_then(|p| std::fs::read_to_string(p).ok())
                .map(|t| t.lines().map(|s| s.to_string()).filter(|l| !l.starts_with(&format!("{}=", env_name))).collect())
                .unwrap_or_else(|| vec!["# freehand-rs 密钥配置(--setup 生成)".into(), "# 注意: 本文件含密钥, 请勿外传、勿提交到任何仓库".into()]);
            lines.push(format!("{}={}", env_name, key));
            if let Some(p) = &keys_path {
                if let Some(d) = p.parent() { let _ = std::fs::create_dir_all(d); }
                let _ = std::fs::write(p, lines.join("\n") + "\n");
                println!("\n✓ 已写入 {}", p.display());
            }
            println!("\n现在可以直接使用:");
            println!("  freehand-rs -p \"你的任务\"   (无头执行一个任务)");
            println!("  freehand-rs                 (交互模式)");
            println!("  freehand-rs --doctor        (自检)");
            println!("想再加一个渠道做备份? 重跑 freehand-rs --setup 即可, 已有配置不会被覆盖。");
        }
    }
}

fn ask(prompt: &str) -> String {
    print!("{}", prompt);
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    line.trim().to_string()
}

/// 真实测通: 发一条真实对话(非 ping), 401/403/429/超时都有人话解释
async fn verify_key(base: &str, model: &str, key: &str) -> Result<u128, String> {
    let client = if crate::config::is_cn_endpoint(base) { crate::router::http_noproxy() } else { crate::router::http() };
    let body = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": "你好"}],
        "max_tokens": 8, "stream": false
    });
    let t0 = std::time::Instant::now();
    let resp = client
        .post(format!("{}/chat/completions", base.trim_end_matches('/')))
        .bearer_auth(key)
        .json(&body)
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("网络请求失败({}) — 国内渠道请确认没有全局代理拦截直连", e))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    match status {
        200 => {
            let v: serde_json::Value = serde_json::from_str(&text).map_err(|_| "响应非 JSON".to_string())?;
            if v["error"].is_null() {
                Ok(t0.elapsed().as_millis())
            } else {
                Err(format!("服务端返回错误: {}", v["error"].to_string().chars().take(120).collect::<String>()))
            }
        }
        401 | 403 => Err("Key 无效(401/403) — 请检查是否复制完整、令牌是否已生效".into()),
        429 => Err("触发限流(429) — Key 本身有效, 稍后再试或换一个渠道".into()),
        s => Err(format!("HTTP {} — {}", s, text.chars().take(160).collect::<String>())),
    }
}

/// v5.8: /set 聊天中交互式 LLM 自定义配置 → 写 ~/.freehand/config.json 并热重载
/// 子命令: /set show 查看当前分流池 | /set reset 删配置回内置档 | /set 直接进向导
fn run_llm_set(cfg: &mut Config, sub: &str) {
    if sub == "show" {
        println!("═══ 当前分流池 ═══");
        for p in &cfg.providers {
            let key = if p.api_key.len() > 8 { format!("{}…", &p.api_key[..8]) } else { "(空)".into() };
            println!("  {} {} @ {} [key {}] {}", p.name, p.model, p.api_base, key,
                if p.no_proxy { "(直连)" } else { "(代理)" });
        }
        let path = config::config_path().map(|p| p.display().to_string()).unwrap_or_default();
        println!("配置文件: {} (存在={})", path, config::config_exists());
        return;
    }
    if sub == "reset" {
        let path = config::config_path();
        if let Ok(p) = &path {
            if p.exists() {
                let _ = std::fs::remove_file(p);
            }
        }
        *cfg = config::default_config();
        let head = cfg.providers.first().map(|p| format!("{}({})", p.name, p.model)).unwrap_or_default();
        println!("✓ 已删除配置文件, 回到内置档: {}", head);
        return;
    }
    println!("═══ LLM 自定义配置(v0.6.1: 编辑当前值) ═══");
    let (cur_base, cur_model) = cfg.providers.first()
        .map(|p| (p.api_base.clone(), p.model.clone()))
        .unwrap_or_else(|| (config::ARK_BASE.to_string(), config::ARK_MODEL.to_string()));
    println!("当前主力: {} @ {}", cur_model, cur_base);
    println!("直接回车 = 沿用当前值(首次无配置则回退火山 doubao 默认档)\n");
    let ask = |prompt: &str| -> String {
        print!("{} ", prompt);
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        line.trim().to_string()
    };
    let base_in = ask("1/4 API 地址:");
    let model_in = ask("2/4 模型名:");
    let key_in = ask("3/4 API Key(回车=沿用当前):");
    let style_in = ask("4/4 协议 1=chat(OpenAI兼容) 2=responses [1]:");
    let base = if base_in.is_empty() { cur_base } else { base_in.trim_end_matches('/').to_string() };
    let model = if model_in.is_empty() { cur_model } else { model_in };
    let key = if key_in.is_empty() {
        cfg.providers.first().map(|p| p.api_key.clone()).unwrap_or_default()
    } else {
        key_in
    };
    if key.is_empty() {
        println!("✗ 未提供 Key 且当前无可用 Key, 配置未保存");
        return;
    }
    let style = if style_in.trim() == "2" || style_in.eq_ignore_ascii_case("responses") { "responses" } else { "chat" };
    let raw = json!({
        "providers": [{
            "name": "custom", "api_base": base, "api_key": key, "model": model,
            "style": style, "priority": 1, "window_tokens": 200_000
        }]
    });
    let path = match config::config_path() {
        Ok(p) => p,
        Err(e) => { println!("✗ 无法定位配置目录: {}", e); return; }
    };
    if let Some(d) = path.parent() { let _ = std::fs::create_dir_all(d); }
    if let Err(e) = std::fs::write(&path, serde_json::to_string_pretty(&raw).unwrap_or_default()) {
        println!("✗ 写配置失败: {}", e);
        return;
    }
    match config::load_config() {
        Ok(c) => {
            let head = c.providers.first().map(|p| format!("{}({} @ {})", p.name, p.model, p.api_base)).unwrap_or_default();
            *cfg = c;
            println!("✓ 已写入 {} 并生效: {}", path.display(), head);
            println!("  下次启动自动加载此配置; 想改回内置档删除该文件即可");
        }
        Err(e) => println!("✗ 配置重载失败, 保持原配置: {}", e),
    }
}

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

// ---------------- git 自动检查点(每 2 轮, 仅无头模式) ----------------
/// 始终在任务工作目录里跑: 否则 daemon 会在"启动它的那个目录"里 git add -A
fn git_checkpoint(turn: u64, headless: bool) {
    if !headless || turn % 2 != 0 {
        return;
    }
    use std::process::Command;
    let wd = events::task_workdir();
    let git = |args: &[&str]| -> Option<std::process::Output> {
        let mut c = Command::new("git");
        c.args(args);
        if let Some(w) = &wd {
            c.current_dir(w);
        }
        c.output().ok()
    };
    let in_repo = matches!(git(&["rev-parse", "--is-inside-work-tree"]), Some(ref o) if o.status.success());
    if !in_repo {
        let _ = git(&["init", "."]);
    }
    let _ = git(&["add", "-A"]);
    let msg = format!("checkpoint: after turn {} (freehand-rs auto)", turn);
    let ok = matches!(git(&["commit", "-m", &msg]), Some(ref o) if o.status.success());
    if ok {
        eprintln!("[git] checkpoint 已提交(turn {})", turn);
    }
}

// ---------------- CLI ----------------
/// 子命令集
#[derive(clap::Subcommand, Debug)]
enum Cmd {
    /// agent 控制面: freehand-rs ctl <submit|status|tail|wait|list|cancel|heartbeat|up|down>
    Ctl {
        #[command(subcommand)]
        cmd: ctl::Ctl,
    },
}

#[derive(Parser)]
#[command(name = "freehand-rs", version, about = "Freehand-style minimal agent harness (Rust) — 内置 LLM 分流")]
struct Args {
    /// 无头模式: 直接执行任务后退出
    #[arg(short = 'p')]
    prompt: Option<String>,

    /// 续接最近一次会话
    #[arg(short = 'c')]
    resume: bool,

    /// 自检: bash/网络/配置/密钥/免费档新鲜度体检后退出
    #[arg(long)]
    doctor: bool,

    /// 遥测聚合报告(任务成功率/缓存命中/供应商分布)
    #[arg(long)]
    report: bool,

    /// 注入技能目录: 目录下所有 .md(SKILL.md 优先)拼入系统上下文, 上限 12KB
    #[arg(long)]
    skills: Option<String>,

    /// 新手配置向导: 交互填写免费 key, 生成 ~/.freehand/keys.env
    #[arg(long)]
    setup: bool,

    /// MCP stdio server 模式(供 MCP 客户端把本 agent 当工具调用)
    #[arg(long)]
    mcp_serve: bool,

    /// 常驻守护进程模式(内部: ctl up 拉起)
    #[arg(long, hide = true)]
    daemon: bool,

    /// 子命令
    #[command(subcommand)]
    cmd: Option<Cmd>,

    /// 危险命令放行(无头模式默认拦截; 交互模式改为逐条确认)
    #[arg(long)]
    yolo: bool,

    /// 本地状态面板: --serve [端口](默认 7788, 只读)
    #[arg(long, num_args = 0..=1, default_missing_value = "7788", value_name = "PORT")]
    serve: Option<u16>,

    /// 每任务墙钟预算(秒): 到点即停; 默认取配置 task_timeout_s(1800), 0=不限
    #[arg(long, value_name = "SECONDS")]
    max_seconds: Option<u64>,
}

struct TurnOutcome {
    status: String, // done | max_turns | stalled | error | cancelled | timeout
    reply: String,
    calls: u32,
    attempts: u32,
    providers: Vec<String>,
    turns: u64,
}

// ---------------- 一轮循环: 调模型→消化→执行工具→循环 ----------------
// 停止信号(取消位/墙钟预算)在三类 await 处抢占: LLM 调用、摘要、工具执行;
// shell/subtask 在工具内部自行监听, 保证被杀的是整棵进程树
async fn run_loop(cfg: &Config, sess: &mut Session, state: &mut RouterState, max_turns: u64, headless: bool) -> TurnOutcome {
    let kind = tools::shell_kind();
    let program = match kind {
        ShellKind::Bash => resolve_bash(&cfg.bash_path),
        ShellKind::PowerShell => "powershell".to_string(),
    };
    let start_turn = sess.turn;
    let mut calls_total = 0u32;
    let mut attempts_total = 0u32;
    let mut providers_used: Vec<String> = Vec::new();
    let mut stall_streak = 0u32;
    let mut last_turn_out = String::new();
    macro_rules! mk_outcome {
        ($status:expr, $reply:expr) => {
            TurnOutcome { status: $status.to_string(), reply: $reply, calls: calls_total, attempts: attempts_total, providers: providers_used, turns: sess.turn - start_turn }
        };
    }
    macro_rules! stop_outcome {
        ($s:expr) => {{
            let s: events::Stop = $s;
            events::emit("task_stop", json!({"reason": s.label(), "turn": sess.turn}));
            match s {
                events::Stop::Cancelled => mk_outcome!("cancelled", "cancelled by request".to_string()),
                events::Stop::Timeout => mk_outcome!("timeout", "task exceeded its wall-clock budget (max_seconds)".to_string()),
            }
        }};
    }
    loop {
        if sess.turn - start_turn >= max_turns {
            return mk_outcome!("max_turns", format!("max_turns={} reached", max_turns));
        }
        if let Some(s) = events::stop_reason() {
            return stop_outcome!(s);
        }
        sess.turn += 1;
        sess.save().ok();
        events::emit("turn_start", json!({"turn": sess.turn, "__patch": {"turn": sess.turn, "phase": "llm_call"}}));

        // 上下文压缩(硬阈值 85% × 最小窗口)
        let min_window = cfg.providers.iter().map(|p| p.window_tokens).min().unwrap_or(131_072);
        session::compact_context(sess, min_window);

        // LLM 滚动摘要(70% 软线触发; 失败静默回退纯截断)
        if sess_tokens(sess) as f64 >= min_window as f64 * 0.70 {
            tokio::select! {
                r = session::summarize_old_turns(cfg, sess, min_window) => { let _ = r; }
                s = events::stop_signal() => return stop_outcome!(s),
            }
        }

        // git 自动检查点(每 2 轮)
        git_checkpoint(sess.turn, headless);

        // LLM 调用与停止信号并联: 取消/预算到期立即返回, 不等供应商超时
        let (out_items, usage, prov_name, attempts) = tokio::select! {
            r = call_model_routed(cfg, sess, state) => match r {
                Ok(r) => r,
                Err(e) => return mk_outcome!("error", format!("{}", e)),
            },
            s = events::stop_signal() => return stop_outcome!(s),
        };
        attempts_total += attempts;
        providers_used.push(prov_name.clone());
        sess.in_tok += usage.in_tok;
        sess.cached_tok += usage.cached;
        sess.out_tok += usage.out_tok;
        events::emit("llm_done", json!({"provider": prov_name, "turn": sess.turn, "in_tok": usage.in_tok, "out_tok": usage.out_tok, "cached": usage.cached, "attempts": attempts, "__patch": {"provider": prov_name, "turn": sess.turn, "phase": "tools"}}));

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

        // 计量行
        let elapsed = sess.started.elapsed().as_secs();
        let meter = format!(
            "turn {} via {} | ctx ~{} tok (approx) | in {} (cached {}) | out {} | cost n/a | elapsed {}s",
            sess.turn, prov_name, sess.ctx_tokens(), sess.in_tok, sess.cached_tok, sess.out_tok, elapsed
        );
        if headless {
            eprintln!("[{}] {}", sess.turn, meter);
        }
        sess.append_meter(&meter);
        sess.save().ok();

        if pending_calls.is_empty() {
            return mk_outcome!("done", reply);
        }

        // ── 工具执行: shell/file 类串行(有序依赖), subtask 并行(A5) ──
        let classified = classify_calls(&pending_calls, cfg);

        let mut outputs: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        // 串行: shell / 文件 / grep(有序依赖); 每个工具带 ≤200 字符脱敏摘要进事件流
        for c in &classified {
            events::emit("tool_call", json!({"tool": c.name, "call_id": c.id, "summary": events::tool_summary(&c.name, &c.args),
                "__patch": {"phase": format!("tool:{}", c.name)}}));
            let (out, changed) = match &c.p {
                // shell 内部自己监听停止信号并杀整棵进程树, 外层不再并联(并联只能杀到直接子进程)
                Pending::Shell(..) | Pending::Sub(_) => exec_tool(&c.p, kind, &program, headless).await,
                _ => tokio::select! {
                    o = exec_tool(&c.p, kind, &program, headless) => o,
                    s = events::stop_signal() => {
                        events::emit("tool_abort", json!({"tool": c.name, "reason": s.label()}));
                        flush_call_outputs(sess, &pending_calls, &mut outputs);
                        return stop_outcome!(s);
                    }
                },
            };
            if let Some(f) = changed {
                sess.record_change(&f);
            }
            if !matches!(c.p, Pending::Sub(_)) {
                outputs.insert(c.id.clone(), out);
            }
        }
        events::emit("tools_done", json!({"count": outputs.len(), "__patch": {"phase": "turn_end"}}));

        // 并行: subtask(停止信号触发时杀它们的整棵进程树, 子会话随即返回, 不会挂到 900s)
        let subs: Vec<(String, String)> = classified.iter()
            .filter_map(|c| match &c.p {
                Pending::Sub(prompt) => Some((c.id.clone(), prompt.clone())),
                _ => None,
            })
            .collect();
        if !subs.is_empty() {
            if headless {
                eprintln!("[tool] {} 个 subtask 并行执行", subs.len());
            }
            let handles: Vec<tokio::task::JoinHandle<String>> = subs.iter()
                .map(|(_, pr)| {
                    let pr = pr.clone();
                    tokio::spawn(async move { run_subtask(pr).await })
                })
                .collect();
            let watcher = tokio::spawn(async move {
                let s = events::stop_signal().await;
                events::emit("tool_abort", json!({"tool": "subtask", "reason": s.label()}));
                tools::kill_all_subtasks();
            });
            let mut sub_out = Vec::new();
            for h in handles {
                sub_out.push(match tokio::time::timeout(std::time::Duration::from_secs(960), h).await {
                    Ok(Ok(s)) => s,
                    _ => "subtask: join failed or timed out".to_string(),
                });
            }
            watcher.abort();
            for ((cid, _), out) in subs.iter().zip(sub_out.into_iter()) {
                outputs.insert(cid.clone(), out);
            }
        }

        let mut out_accum = String::new();
        for (call_id, _, _) in &pending_calls {
            let out = outputs.remove(call_id).unwrap_or_else(|| format!("{}: no result", call_id));
            let out = truncate_output(&out);
            out_accum.push_str(&out);
            out_accum.push('\n');
            sess.push(json!({"type": "function_call_output", "call_id": call_id, "output": out}));
        }

        // 停滞检测(连续 5 轮工具输出完全相同 → 判定死循环)
        if !out_accum.trim().is_empty() && out_accum == last_turn_out {
            stall_streak += 1;
        } else {
            stall_streak = 1;
            last_turn_out = out_accum.clone();
        }
        if stall_streak >= 5 {
            return mk_outcome!("stalled", format!("连续 {} 轮工具输出完全相同, 判定执行停滞而终止。建议: 换任务表述 / 检查环境 / 拆小任务", stall_streak));
        }

        // C4: on_turn_end 钩子(配置了才跑; 失败不致命)
        if let Some(cmd) = &cfg.hooks.on_turn_end {
            let cmd = cmd.clone();
            let turn = sess.turn;
            tokio::spawn(async move {
                ops::run_hook(&cmd, vec![("FREEHAND_TURN", turn.to_string())], "on_turn_end").await;
            });
        }
        sess.save().ok();
    }
}

// ---------------- 工具调用分类 + 单工具执行 ----------------
enum Pending { Bad(String), Shell(String, u64), Read(Value), Write(Value), Edit(Value), Grep(Value), WebSearch(Value), Sub(String), Mcp(String, Value) }

struct Call { id: String, name: String, args: Value, p: Pending }

/// 模型给的 function_call → 待执行项(参数非法的不执行, 原样回错误说明)
fn classify_calls(pending: &[(String, String, String)], cfg: &Config) -> Vec<Call> {
    let mut out = Vec::new();
    for (call_id, name, arguments) in pending {
        let parsed: Value = match serde_json::from_str(arguments) {
            Ok(v) => v,
            Err(e) => {
                out.push(Call {
                    id: call_id.clone(),
                    name: name.clone(),
                    args: json!({"raw": arguments.chars().take(200).collect::<String>()}),
                    p: Pending::Bad(format!("{}: arguments must be a JSON object; nothing was run ({})", name, e)),
                });
                continue;
            }
        };
        let p = match name.as_str() {
            "subtask" => match parsed["prompt"].as_str() {
                Some(pr) if !pr.is_empty() => Pending::Sub(pr.to_string()),
                _ => Pending::Bad("subtask: prompt is required; nothing was run".into()),
            },
            "shell" | "bash" => Pending::Shell(
                parsed["command"].as_str().unwrap_or("").to_string(),
                parsed["timeout_s"].as_u64().unwrap_or(cfg.timeout_s).max(1),
            ),
            "read_file" => Pending::Read(parsed.clone()),
            "write_file" => Pending::Write(parsed.clone()),
            "edit_file" => Pending::Edit(parsed.clone()),
            "grep" => Pending::Grep(parsed.clone()),
            "web_search" => Pending::WebSearch(parsed.clone()),
            n if n.starts_with("mcp_") => Pending::Mcp(n.to_string(), parsed.clone()),
            other => Pending::Bad(format!("{}: unknown tool; nothing was run", other)),
        };
        out.push(Call { id: call_id.clone(), name: name.clone(), args: parsed, p });
    }
    out
}

/// 中途停止时把工具结果补进 transcript(未执行的标注 not run), 保证 -c 续接时 tool 配对完整
fn flush_call_outputs(sess: &mut Session, pending: &[(String, String, String)], outputs: &mut std::collections::HashMap<String, String>) {
    for (call_id, _, _) in pending {
        let out = outputs.remove(call_id).unwrap_or_else(|| "[not run: task stopped before this tool executed]".to_string());
        sess.push(json!({"type": "function_call_output", "call_id": call_id, "output": truncate_output(&out)}));
    }
    sess.save().ok();
}

/// 执行单个工具(B4: 危险命令门禁在此)
async fn exec_tool(p: &Pending, kind: ShellKind, program: &str, headless: bool) -> (String, Option<String>) {
    match p {
        Pending::Bad(msg) => (msg.clone(), None),
        Pending::Shell(command, timeout_s) => {
            // B4: 危险命令门禁(交互确认 / 无头拦截 / --yolo 放行)
            if let Some(why) = tools::is_dangerous(command) {
                let yolo = std::env::var("FREEHAND_YOLO").map(|v| v == "1").unwrap_or(false);
                let allowed = if yolo {
                    eprintln!("[gate] --yolo 放行危险命令: {}", command);
                    true
                } else if headless {
                    false // 无头无人工确认, 默认拦截
                } else {
                    confirm_interactive(command, &why)
                };
                if !allowed {
                    eprintln!("[gate] 危险命令已拦截({}): {}", why, command);
                    events::emit("gate_blocked", json!({"command": events::redact(command), "why": why, "__patch": {"phase": "gate_blocked"}}));
                    return (format!("危险命令被拦截(原因: {}) — 命令未执行。若确需执行: 交互模式在确认提示输入 y; 无头模式加 --yolo 参数重跑", why), None);
                }
            }
            run_shell_arm(kind, program, command, *timeout_s, headless).await
        }
        Pending::Read(v) => (run_read_file(v), None),
        Pending::Write(v) => run_write_file(v),
        Pending::Edit(v) => run_edit_file(v),
        Pending::Grep(v) => (run_grep(v), None),
        Pending::WebSearch(v) => (tools::run_web_search(v).await, None),
        Pending::Mcp(ns, v) => (mcp::dispatch(ns, v.clone()).await, None),
        Pending::Sub(_) => (String::new(), None), // 并行阶段处理
    }
}

async fn run_shell_arm(kind: ShellKind, program: &str, command: &str, timeout_s: u64, headless: bool) -> (String, Option<String>) {
    if headless { eprintln!("[tool] shell({:?}) → 执行", kind); }
    let o = run_shell(kind, program, command, timeout_s).await;
    if headless { eprintln!("[tool] shell({:?}) → {} chars", kind, o.len()); }
    (o, None)
}

fn confirm_interactive(command: &str, why: &str) -> bool {
    print!("⚠ 危险命令({}): {} — 允许执行? [y/N] ", why, command);
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    { let n = std::io::stdin().read_line(&mut line).unwrap_or(0); n > 0 && line.trim().eq_ignore_ascii_case("y") }
}

fn print_products(sess: &Session) {
    if !sess.changed_files.is_empty() {
        println!("\n[产物] 本任务改动/生成 {} 个文件:", sess.changed_files.len());
        for f in &sess.changed_files {
            println!("  - {}", f);
        }
    }
}

#[tokio::main]
async fn main() {
    fix_console_cp();
    load_keys_env(false);
    let args = match Args::try_parse() {
        Ok(a) => a,
        Err(e) => {
            // 退出码契约: 用法错误=4(clap 默认的 2 已保留给"daemon 不可达"); --help/--version 仍为 0
            let code = if matches!(e.kind(), clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion) { 0 } else { 4 };
            let _ = e.print();
            std::process::exit(code);
        }
    };
    if args.setup {
        run_setup().await;
        return;
    }
    if args.daemon {
        daemon::run().await;
        return;
    }
    if let Some(Cmd::Ctl { cmd }) = args.cmd {
        let code = ctl::dispatch(cmd).await;
        std::process::exit(code);
    }
    if args.mcp_serve {
        if let Err(e) = mcpserver::serve().await { eprintln!("[mcp-serve] 异常退出: {e}"); }
        return;
    }
    if args.doctor {
        ops::run_doctor().await;
        return;
    }
    if args.report {
        ops::show_report();
        return;
    }
    if let Some(port) = args.serve {
        if let Err(e) = serve::serve(port).await {
            eprintln!("[serve] 异常退出: {}", e);
        }
        return;
    }
    if args.yolo {
        std::env::set_var("FREEHAND_YOLO", "1");
    }

    // 配置(文件/内置档 + 强模型档注入): 无头/交互/daemon 三种入口同一加载路径
    let mut cfg = config::load_config_full();

    // C6: MCP server 连接(配置驱动, 默认无 → 零开销)
    let (mcp_c, mcp_t) = mcp::init_from_config(&cfg).await;
    if mcp_c > 0 {
        eprintln!("[mcp] {} 个 server / {} 个工具已注册", mcp_c, mcp_t);
    }

    // 分流池预览
    let mut state = RouterState::load();
    let mut pool: Vec<String> = Vec::new();
    for p in &cfg.providers {
        let tag = if state.available(p) { "✓" } else { "⏸" };
        let budget = if p.daily_budget > 0 {
            format!(", 预算 {}/{}", state.used_of(&p.name), p.daily_budget)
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

    // C5: --skills 技能注入(目录 *.md, SKILL.md 优先, 总量 ≤12KB)
    if let Some(dir) = &args.skills {
        let mut buf = String::new();
        let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
            .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.extension().map(|x| x == "md").unwrap_or(false)).collect())
            .unwrap_or_default();
        paths.sort_by_key(|p| !p.file_name().map(|n| n == "SKILL.md").unwrap_or(false)); // SKILL.md 优先
        for p in paths {
            if buf.len() > 12_000 { break; }
            if let Ok(t) = std::fs::read_to_string(&p) {
                buf.push_str(&format!("═══ {} ═══\n{}\n\n", p.file_name().unwrap_or_default().to_string_lossy(), t.trim()));
            }
        }
        if !buf.is_empty() {
            let text: String = buf.chars().take(12_000).collect();
            sess.push(json!({
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": format!("[skills] 以下附加技能说明适用于本任务, 优先遵循:\n{}", text)}]
            }));
            eprintln!("[skills] 已注入 {} 字节技能说明", text.len());
        } else {
            eprintln!("[skills] 目录无 .md 文件: {}", dir);
        }
    }

    if let Some(prompt) = args.prompt {
        // 无头模式
        sess.push(json!({
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": prompt.clone()}]
        }));
        // 计划文件模式——多步任务强制先写 plan.md 并逐项推进
        sess.push(json!({
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "[framework note] If this task involves multiple steps, FIRST create plan.md listing every step, then work through them one by one — updating plan.md (mark done items) as you go. The task is only complete when every plan item is done. Simple single-step tasks may skip this."}]
        }));
        sess.save().ok();
        // 任务上下文(不落盘): 取消位 + 墙钟预算; 默认取配置 task_timeout_s, --max-seconds 覆盖, 0=不限
        let budget = args.max_seconds.unwrap_or(cfg.task_timeout_s);
        events::begin_task(&format!("h-{:x}", events::now_ms()), &prompt, None, budget, false);
        let outcome = run_loop(&cfg, &mut sess, &mut state, cfg.max_turns, true).await;
        events::end_task(&outcome.status, Some(&outcome), None);
        println!("{}", outcome.reply);
        print_products(&sess);
        // C4: on_task_done 钩子
        if let Some(cmd) = &cfg.hooks.on_task_done {
            ops::run_hook(cmd, vec![
                ("FREEHAND_STATUS", outcome.status.clone()),
                ("FREEHAND_FILES", sess.changed_files.join(",")),
            ], "on_task_done").await;
        }
        // D1: ntfy
        ops::notify_ntfy(&prompt, &outcome.status, outcome.calls).await;
        // A2: 遥测
        let stat = ops::TaskStat {
            status: outcome.status.clone(),
            turns: outcome.turns,
            calls: outcome.calls,
            attempts: outcome.attempts,
            in_tok: sess.in_tok,
            cached: sess.cached_tok,
            out_tok: sess.out_tok,
            compactions: sess.compactions,
            providers: outcome.providers.clone(),
            files: sess.changed_files.clone(),
            duration_ms: sess.started.elapsed().as_millis(),
            prompt: prompt.clone(),
        };
        ops::record_telemetry("headless", &stat);
        if outcome.status != "done" {
            std::process::exit(1);
        }
    } else {
        // 交互模式: 循环读入, exit/quit 退出, /set 配置 LLM
        eprintln!("[chat] 交互模式: 输入任务后回车; /set 配置LLM; exit 退出; 每轮自动选路");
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
            if t == "/set" || t.starts_with("/set ") {
                let sub = t.strip_prefix("/set").unwrap_or("").trim().to_string();
                run_llm_set(&mut cfg, &sub);
                continue;
            }
            sess.push(json!({
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": t}]
            }));
            sess.save().ok();
            // 交互模式不限预算(用户在场, Ctrl+C 可停), 仍建上下文保证每轮从干净状态起步
            events::begin_task(&format!("i-{:x}", events::now_ms()), &t, None, 0, false);
            let outcome = run_loop(&cfg, &mut sess, &mut state, cfg.max_turns, false).await;
            events::end_task(&outcome.status, Some(&outcome), None);
            if outcome.status == "error" {
                println!("[错误] {}", outcome.reply);
            } else {
                println!("{}", outcome.reply);
                print_products(&sess);
            }
            if let Some(cmd) = &cfg.hooks.on_task_done {
                ops::run_hook(cmd, vec![
                    ("FREEHAND_STATUS", outcome.status.clone()),
                    ("FREEHAND_FILES", sess.changed_files.join(",")),
                ], "on_task_done").await;
            }
        }
    }
}
