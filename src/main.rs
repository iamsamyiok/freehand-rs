// freehand-rs v5.9 — Rust 极简 agent harness(单工具哲学 + 模型自管上下文)
// v5.9: meter 行带 provider 名 / /set 编辑当前值语义 / 向导去重
// v5.8: 火山 doubao 内置主力档 / /set show|reset 子命令 / doctor ARK 体检行 / 死代码清理
// v5.3: 输出截断 / 停滞检测 / ntfy / --doctor / 缓存三源
// v5.4: B1 模块化(config/session/router/tools/ops) | C1 read/write/edit_file | C2 grep
//       A1 语义压缩(write/edit arguments 瘦身) | A3 路由成功率自学习 | A5 subtask 并行
//       A2 遥测 JSONL + --report | C3 产物清单 | C4 hooks | C5 --skills 注入 | D2 免费档新鲜度
// 用法: -p "任务" 无头 / -c 续会话 / --doctor 自检 / --report 遥测报告 / --skills <目录> 注入技能

mod config;
mod mcp;
mod mcpserver;
mod ops;
mod router;
mod serve;
mod session;
mod tools;

use clap::Parser;
use config::{config_exists, load_config, strong_provider, Config};
use router::{call_model_routed, RouterState};
use serde_json::{json, Value};
use session::{sess_tokens, Session};
use std::io::Write;
use std::path::PathBuf;
use tools::{resolve_bash, run_grep, run_read_file, run_edit_file, run_write_file, run_shell, run_subtask, truncate_output, ShellKind};

// ---------------- Windows 控制台 UTF-8(中文输入输出) ----------------
/// v5.6 小白友好: keys.env 自动加载(exe 目录 → ~/.freehand/keys.env; 不覆盖真实环境变量)
fn load_keys_env() {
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
                    if !k.is_empty() && !v.is_empty() && std::env::var(k).is_err() {
                        std::env::set_var(k, v);
                        loaded += 1;
                    }
                }
            }
            if loaded > 0 {
                eprintln!("[keys] 已从 {} 加载 {} 个密钥", p.display(), loaded);
            }
        }
    }
}

/// v5.6 小白友好: --setup 交互向导, 生成 ~/.freehand/keys.env
fn run_setup() {
    println!("═══ freehand-rs 配置向导 ═══");
    if let Some(home) = dirs::home_dir() {
        println!("密钥将写入: {} (纯文本, 请勿外传/勿提交到任何仓库)", home.join(".freehand/keys.env").display());
    }
    println!("两个渠道都免费: OpenRouter(openrouter.ai/keys) · 魔搭(modelscope.cn, 每日2000次)");
    println!("回车跳过不想填的项; 至少填一个即可使用。
");
    let ask = |prompt: &str| -> String {
        print!("{} ", prompt);
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        line.trim().to_string()
    };
    let mut out = String::from("# freehand-rs 密钥配置(--setup 生成)
# 注意: 本文件含密钥, 请勿外传、勿提交到任何仓库
");
    let or = ask("1/2 OpenRouter API Key:");
    if !or.is_empty() { out.push_str(&format!("OPENROUTER_API_KEY={}
", or)); }
    let ms = ask("2/2 ModelScope Token(推荐, 每日2000次免费):");
    if !ms.is_empty() { out.push_str(&format!("MODELSCOPE_API_TOKEN={}
", ms)); }
    if or.is_empty() && ms.is_empty() {
        println!("两项都未填写, 未生成文件。");
        return;
    }
    let strong = ask("可选: 强模型兜底 STRONG_BASE(回车跳过):");
    if !strong.is_empty() {
        out.push_str(&format!("STRONG_BASE={}
", strong));
        out.push_str(&format!("STRONG_MODEL={}
", ask("可选: STRONG_MODEL:")));
        out.push_str(&format!("STRONG_API_KEY={}
", ask("可选: STRONG_API_KEY:")));
    }
    if let Some(home) = dirs::home_dir() {
        let d = home.join(".freehand");
        let _ = std::fs::create_dir_all(&d);
        let p = d.join("keys.env");
        std::fs::write(&p, out).expect("写 keys.env 失败");
        println!("
✓ 已写入 {}。
现在可以直接使用:
  freehand-rs -p \"你的任务\"
自检:
  freehand-rs --doctor", p.display());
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
fn git_checkpoint(turn: u64, headless: bool) {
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

    /// 危险命令放行(无头模式默认拦截; 交互模式改为逐条确认)
    #[arg(long)]
    yolo: bool,

    /// 本地状态面板: --serve [端口](默认 7788, 只读)
    #[arg(long, num_args = 0..=1, default_missing_value = "7788", value_name = "PORT")]
    serve: Option<u16>,
}

struct TurnOutcome {
    status: String, // done | max_turns | stalled | error
    reply: String,
    calls: u32,
    attempts: u32,
    providers: Vec<String>,
    turns: u64,
}

// ---------------- 一轮循环: 调模型→消化→执行工具→循环 ----------------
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
    loop {
        if sess.turn - start_turn >= max_turns {
            return TurnOutcome { status: "max_turns".into(), reply: format!("max_turns={} reached", max_turns), calls: calls_total, attempts: attempts_total, providers: providers_used, turns: sess.turn - start_turn };
        }
        sess.turn += 1;
        sess.save().ok();

        // 上下文压缩(硬阈值 85% × 最小窗口)
        let min_window = cfg.providers.iter().map(|p| p.window_tokens).min().unwrap_or(131_072);
        session::compact_context(sess, min_window);

        // LLM 滚动摘要(70% 软线触发; 失败静默回退纯截断)
        if sess_tokens(sess) as f64 >= min_window as f64 * 0.70 {
            let _ = session::summarize_old_turns(cfg, sess, min_window).await;
        }

        // git 自动检查点(每 2 轮)
        git_checkpoint(sess.turn, headless);

        let (out_items, usage, prov_name, attempts) = match call_model_routed(cfg, sess, state).await {
            Ok(r) => r,
            Err(e) => {
                return TurnOutcome { status: "error".into(), reply: format!("{}", e), calls: calls_total, attempts: attempts_total, providers: providers_used, turns: sess.turn - start_turn };
            }
        };
        attempts_total += attempts;
        providers_used.push(prov_name.clone());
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
            return TurnOutcome { status: "done".into(), reply, calls: calls_total, attempts: attempts_total, providers: providers_used, turns: sess.turn - start_turn };
        }

        // ── 工具执行: shell/file 类串行(有序依赖), subtask 并行(A5) ──
        enum Pending { Bad(String), Shell(String, u64), Read(Value), Write(Value), Edit(Value), Grep(Value), Sub(String), Mcp(String, Value) }
        let mut classified: Vec<(String, Pending)> = Vec::new();
        for (call_id, name, arguments) in &pending_calls {
            let parsed: Value = match serde_json::from_str(arguments) {
                Ok(v) => v,
                Err(e) => {
                    classified.push((call_id.clone(), Pending::Bad(format!("{}: arguments must be a JSON object; nothing was run ({})", name, e))));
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
                "read_file" => Pending::Read(parsed),
                "write_file" => Pending::Write(parsed),
                "edit_file" => Pending::Edit(parsed),
                "grep" => Pending::Grep(parsed),
                n if n.starts_with("mcp_") => Pending::Mcp(n.to_string(), parsed),
                other => Pending::Bad(format!("{}: unknown tool; nothing was run", other)),
            };
            classified.push((call_id.clone(), p));
        }

        let mut outputs: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        // 串行: shell / 文件 / grep(有序依赖)
        for (call_id, p) in &classified {
            let (out, changed): (String, Option<String>) = match p {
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
                            (
                                format!("危险命令被拦截(原因: {}) — 命令未执行。若确需执行: 交互模式在确认提示输入 y; 无头模式加 --yolo 参数重跑", why),
                                None,
                            )
                        } else {
                            run_shell_arm(kind, &program, command, *timeout_s, headless).await
                        }
                    } else {
                        run_shell_arm(kind, &program, command, *timeout_s, headless).await
                    }
                }
                Pending::Read(v) => (run_read_file(v), None),
                Pending::Write(v) => run_write_file(v),
                Pending::Edit(v) => run_edit_file(v),
                Pending::Grep(v) => (run_grep(v), None),
                Pending::Mcp(ns, v) => (mcp::dispatch(ns, v.clone()).await, None),
                Pending::Sub(_) => continue, // 并行阶段处理
            };
            if let Some(f) = changed {
                sess.record_change(&f);
            }
            outputs.insert(call_id.clone(), out);
        }
        // 并行: subtask
        let subs: Vec<(String, String)> = classified.iter()
            .filter_map(|(cid, p)| match p {
                Pending::Sub(prompt) => Some((cid.clone(), prompt.clone())),
                _ => None,
            })
            .collect();
        if !subs.is_empty() {
            if headless {
                eprintln!("[tool] {} 个 subtask 并行执行", subs.len());
            }
            let mut handles = Vec::new();
            for (_, pr) in &subs {
                let pr = pr.clone();
                handles.push(tokio::spawn(async move { run_subtask(pr).await }));
            }
            let mut sub_out = Vec::new();
            for h in handles {
                sub_out.push(h.await.unwrap_or_else(|_| "subtask: join failed".into()));
            }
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
            return TurnOutcome { status: "stalled".into(),
                reply: format!("连续 {} 轮工具输出完全相同, 判定执行停滞而终止。建议: 换任务表述 / 检查环境 / 拆小任务", stall_streak),
                calls: calls_total, attempts: attempts_total, providers: providers_used, turns: sess.turn - start_turn };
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
    load_keys_env();
    let args = Args::parse();
    if args.setup {
        run_setup();
        return;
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
        serve::serve(port).await;
        return;
    }
    if args.yolo {
        std::env::set_var("FREEHAND_YOLO", "1");
    }

    let mut cfg = if config_exists() {
        match load_config() {
            Ok(c) => {
                eprintln!("[config] 已加载 {}", config::config_path().unwrap_or_default().display());
                c
            }
            Err(e) => {
                eprintln!("[config] 配置解析失败, 使用内置免费档: {}", e);
                config::default_config()
            }
        }
    } else {
        config::default_config()
    };

    // 强模型档统一注入(存在 STRONG_* 环境变量即生效)
    if let Some(sp) = strong_provider() {
        if !cfg.providers.iter().any(|p| p.name == sp.name) {
            cfg.providers.push(sp);
            cfg.providers.sort_by_key(|p| p.priority);
        }
    }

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
        let outcome = run_loop(&cfg, &mut sess, &mut state, cfg.max_turns, true).await;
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
            let outcome = run_loop(&cfg, &mut sess, &mut state, cfg.max_turns, false).await;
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
