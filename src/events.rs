// events.rs — 任务事件总线(v0.6.5): seq 单调 + JSONL 落盘 + 取消位 + status.json 同步
//   + 任务上下文(工作目录/墙钟预算/停止信号) + 参数摘要脱敏 + 重启孤儿对账
// 设计: 单写者(队列制串行), 全局当前任务上下文; 消费方(GUI/agent/tail)读同一 events.jsonl
// 时间戳一律 epoch 毫秒(数字, 可比较/算 age); seq 从 0 单调递增支持断点续传
use regex::Regex;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// 终态集合(ctl 退出码: done=0, 其余=1)
pub const TERMINAL: [&str; 4] = ["done", "failed", "cancelled", "timeout"];

pub fn is_terminal(state: &str) -> bool {
    TERMINAL.contains(&state)
}

/// 停止原因: 取消位 / 墙钟预算到期
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stop {
    Cancelled,
    Timeout,
}

impl Stop {
    pub fn label(self) -> &'static str {
        match self {
            Stop::Cancelled => "cancelled",
            Stop::Timeout => "timeout",
        }
    }
}

pub struct TaskCtx {
    pub task_id: String,
    pub seq: AtomicU64,
    pub cancel: AtomicBool,
    pub deadline_ms: AtomicU64, // 0 = 无墙钟预算
    pub dir: PathBuf,
    pub workdir: PathBuf,
    pub persist: bool, // false = 无头/交互模式: 只用取消位与预算, 不落盘
}

static CUR: Mutex<Option<TaskCtx>> = Mutex::new(None);

pub fn tasks_root() -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".freehand").join("tasks")
}

/// 每任务默认沙箱工作目录的根: ~/.freehand/work/<task_id>
pub fn work_root() -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".freehand").join("work")
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// 任务开始: 建立上下文(daemon 任务同时落盘 events.jsonl + status.json)
/// workdir=None: daemon 任务 → 默认沙箱 work_root()/<task_id>; 无头/交互 → 沿用进程 cwd
/// max_seconds=0 表示不限预算; persist=false 表示不落盘(无头/交互模式)
pub fn begin_task(task_id: &str, prompt: &str, workdir: Option<&Path>, max_seconds: u64, persist: bool) {
    let workdir = match workdir {
        Some(w) => w.to_path_buf(),
        None if persist => work_root().join(task_id),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let deadline_ms = if max_seconds > 0 { now_ms().saturating_add(max_seconds.saturating_mul(1000)) } else { 0 };
    let dir = tasks_root().join(task_id);
    let ctx = TaskCtx {
        task_id: task_id.to_string(),
        seq: AtomicU64::new(0),
        cancel: AtomicBool::new(false),
        deadline_ms: AtomicU64::new(deadline_ms),
        dir,
        workdir: workdir.clone(),
        persist,
    };
    if persist {
        let _ = fs::create_dir_all(&ctx.dir);
        let _ = fs::create_dir_all(&workdir);
        // 排队时已写过 status.json(queued_ms): 在其基础上翻成 running
        let mut status = read_status(&ctx.dir).unwrap_or_else(|_| json!({}));
        status["task_id"] = json!(task_id);
        status["prompt"] = json!(prompt.chars().take(200).collect::<String>());
        status["state"] = json!("running");
        status["terminal"] = json!(false);
        status["started_ms"] = json!(now_ms());
        status["last_event_ms"] = json!(now_ms());
        status["seq"] = json!(0);
        status["turn"] = json!(0);
        status["provider"] = json!("");
        status["phase"] = json!("starting");
        status["workdir"] = json!(workdir.display().to_string());
        status["max_seconds"] = json!(max_seconds);
        status["deadline_ms"] = json!(deadline_ms);
        write_status(&ctx, status);
    }
    *CUR.lock().unwrap() = Some(ctx);
}

/// 任务结束: 终态事件 + status.json 终态, 清空上下文
pub fn end_task(final_state: &str, outcome: Option<&crate::TurnOutcome>, error: Option<&str>) {
    let mut guard = CUR.lock().unwrap();
    if let Some(ctx) = guard.as_ref() {
        if ctx.persist {
            emit_inner(ctx, "task_end", json!({"final_state": final_state}), None);
            let mut status = read_status(&ctx.dir).unwrap_or_else(|_| json!({}));
            status["state"] = json!(final_state);
            status["terminal"] = json!(true);
            status["phase"] = json!(final_state);
            status["finished_ms"] = json!(now_ms());
            status["seq"] = json!(ctx.seq.load(Ordering::Relaxed).saturating_sub(1));
            if let Some(o) = outcome {
                status["exit"] = json!({
                    "status": o.status,
                    "reply_short": o.reply.chars().take(400).collect::<String>(),
                    "calls": o.calls, "attempts": o.attempts, "turns": o.turns,
                    "providers": o.providers,
                });
            }
            if let Some(e) = error {
                status["error"] = json!(e);
            }
            let _ = fs::write(ctx.dir.join("status.json"), serde_json::to_string_pretty(&status).unwrap_or_default());
        }
    }
    *guard = None;
}

/// 中断当前运行中的任务(daemon 关停用): task_end 事件 + 终态 failed + interrupted 标记
pub fn interrupt_current(reason: &str) -> bool {
    let mut guard = CUR.lock().unwrap();
    let Some(ctx) = guard.as_mut() else { return false };
    ctx.cancel.store(true, Ordering::Relaxed);
    if !ctx.persist {
        return false;
    }
    emit_inner(ctx, "task_end", json!({"final_state": "failed", "reason": reason}), None);
    finalize_dir(&ctx.dir, "failed", &format!("interrupted: {}", reason));
    true
}

/// 写指定任务的终态(不依赖当前上下文; daemon 关停时清算排队任务用)
pub fn finish_task_dir(task_id: &str, state: &str, error: &str) {
    finalize_dir(&tasks_root().join(task_id), state, error);
}

/// 终态落盘(标记 interrupted, 提示调用方可重提)
fn finalize_dir(dir: &Path, state: &str, error: &str) {
    let mut status = read_status(dir).unwrap_or_else(|_| json!({}));
    status["state"] = json!(state);
    status["terminal"] = json!(true);
    status["phase"] = json!(state);
    status["interrupted"] = json!(true);
    status["error"] = json!(error);
    status["finished_ms"] = json!(now_ms());
    status["last_event_ms"] = json!(now_ms());
    let _ = fs::write(dir.join("status.json"), serde_json::to_string_pretty(&status).unwrap_or_default());
}

/// 重启对账: daemon 启动时把上一实例遗留的 running/queued 任务标记为 failed(interrupted)
/// 返回 (running 数, queued 数)。绝不自动重跑 —— 提示词可能已过期/已被别处执行, 由调用方决定是否重提
pub fn reconcile_orphans(root: &Path) -> (usize, usize) {
    let (mut running, mut queued) = (0usize, 0usize);
    let Ok(rd) = fs::read_dir(root) else { return (0, 0) };
    let mut dirs: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    for dir in dirs {
        let Ok(st) = read_status(&dir) else { continue };
        match st["state"].as_str() {
            Some("running") => {
                running += 1;
                append_event_line(&dir, "task_end", json!({"final_state": "failed", "reason": "interrupted"}));
                finalize_dir(&dir, "failed", "interrupted: daemon was not running while this task was active (restart or crash); resubmit to retry");
            }
            Some("queued") => {
                queued += 1;
                finalize_dir(&dir, "failed", "interrupted: daemon stopped before this queued task started; resubmit to retry");
            }
            _ => {}
        }
    }
    (running, queued)
}

/// 追加一行事件(当前上下文之外; 对账补 task_end 用)
fn append_event_line(dir: &Path, etype: &str, data: Value) {
    let seq = read_status(dir).ok().and_then(|s| s["seq"].as_u64()).map(|s| s + 1).unwrap_or(0);
    let line = json!({"ts": now_ms(), "seq": seq, "type": etype, "data": data});
    use std::io::Write;
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(dir.join("events.jsonl")) {
        let _ = writeln!(f, "{}", line);
    }
}

/// 发事件: 追加 events.jsonl; data 可带 "__patch":{...} 同步合并进 status.json(无上下文/不落盘模式 = 空操作)
pub fn emit(etype: &str, mut data: Value) {
    let guard = CUR.lock().unwrap();
    let Some(ctx) = guard.as_ref() else { return };
    if !ctx.persist {
        return;
    }
    let patch: Option<Map<String, Value>> = data
        .as_object_mut()
        .and_then(|o| o.remove("__patch"))
        .and_then(|v| v.as_object().cloned());
    emit_inner(ctx, etype, data, patch);
}

pub fn is_cancelled() -> bool {
    CUR.lock().unwrap().as_ref().map(|c| c.cancel.load(Ordering::Relaxed)).unwrap_or(false)
}

/// 请求取消: 仅当该 id 是当前运行任务时生效
pub fn request_cancel(task_id: &str) -> bool {
    let mut guard = CUR.lock().unwrap();
    if let Some(ctx) = guard.as_mut() {
        if ctx.task_id == task_id {
            ctx.cancel.store(true, Ordering::Relaxed);
            return true;
        }
    }
    false
}

/// 调整当前任务的墙钟截止(epoch 毫秒; 0 = 取消预算) —— 仅供测试模拟预算到期
#[cfg(test)]
pub fn set_deadline_ms(epoch_ms: u64) {
    if let Some(ctx) = CUR.lock().unwrap().as_ref() {
        ctx.deadline_ms.store(epoch_ms, Ordering::Relaxed);
    }
}

/// 当前是否应当停止(同步检查; 无任务上下文 = 不停)
pub fn stop_reason() -> Option<Stop> {
    let guard = CUR.lock().unwrap();
    let ctx = guard.as_ref()?;
    if ctx.cancel.load(Ordering::Relaxed) {
        return Some(Stop::Cancelled);
    }
    let d = ctx.deadline_ms.load(Ordering::Relaxed);
    if d > 0 && now_ms() >= d {
        return Some(Stop::Timeout);
    }
    None
}

/// 停止信号(250ms 轮询): 给 select! 做抢占分支
/// shell / subtask 内部也监听它 —— 只有在工具 future 内部才能"杀整棵进程树后再返回"
pub async fn stop_signal() -> Stop {
    loop {
        if let Some(s) = stop_reason() {
            return s;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

/// 当前任务的工作目录(无任务上下文 = None → 调用方沿用进程 cwd)
pub fn task_workdir() -> Option<PathBuf> {
    CUR.lock().unwrap().as_ref().map(|c| c.workdir.clone())
}

/// 路径解析: 任务上下文内的相对路径 → 相对任务工作目录; 绝对路径/无上下文原样
pub fn resolve_path(p: &str) -> PathBuf {
    let pb = PathBuf::from(p);
    if pb.is_absolute() {
        return pb;
    }
    match task_workdir() {
        Some(w) => w.join(pb),
        None => pb,
    }
}

/// 读取指定任务的 status.json(无当前任务上下文限制, daemon API 用)
pub fn read_task_status(task_id: &str) -> Option<Value> {
    let dir = tasks_root().join(task_id);
    read_status(&dir).ok()
}

pub fn read_status(dir: &Path) -> Result<Value, String> {
    let t = fs::read_to_string(dir.join("status.json")).map_err(|e| e.to_string())?;
    serde_json::from_str(&t).map_err(|e| e.to_string())
}

fn emit_inner(ctx: &TaskCtx, etype: &str, data: Value, patch: Option<Map<String, Value>>) {
    let seq = ctx.seq.fetch_add(1, Ordering::Relaxed);
    let line = json!({"ts": now_ms(), "seq": seq, "type": etype, "data": data});
    use std::io::Write;
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(ctx.dir.join("events.jsonl")) {
        let _ = writeln!(f, "{}", line);
    }
    if let Ok(mut status) = read_status(&ctx.dir) {
        status["last_event_ms"] = json!(now_ms());
        status["seq"] = json!(seq);
        if let (Some(sobj), Some(pobj)) = (status.as_object_mut(), patch) {
            for (k, v) in pobj {
                sobj.insert(k, v);
            }
        }
        let _ = fs::write(ctx.dir.join("status.json"), serde_json::to_string_pretty(&status).unwrap_or_default());
    }
}

fn write_status(ctx: &TaskCtx, v: Value) {
    let _ = fs::write(ctx.dir.join("status.json"), serde_json::to_string_pretty(&v).unwrap_or_default());
}

// ---------------- 脱敏 + tool_call 参数摘要 ----------------
fn redact_res() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        vec![
            // 带前缀的凭据
            Regex::new(r"(?i)(bearer\s+)[A-Za-z0-9._\-]{8,}").unwrap(),
            // 常见 key 形态(OpenAI/OpenRouter/硅基 pk/魔搭 ms/GitHub/AWS/Slack/Google) —— 注意用非捕获组:
            // 带捕获组会被当成"保留前缀"模式, 替换结果变成"密钥原文+[REDACTED]"(单测抓到过)
            Regex::new(r"\b(?:sk-[A-Za-z0-9_\-]{8,}|pk-[A-Za-z0-9]{16,}|ms-[A-Za-z0-9]{16,}|gh[pousr]_[A-Za-z0-9]{20,}|AKIA[0-9A-Z]{16}|xox[baprs]-[A-Za-z0-9\-]{10,}|AIza[0-9A-Za-z_\-]{30,})").unwrap(),
            // key=value / "key": "value" 形态
            Regex::new(r#"(?i)((?:api[_\-]?key|access[_\-]?token|auth[_\-]?token|token|secret|password|passwd)["']?\s*[=:]\s*["']?)[^\s"'`,}&]+"#).unwrap(),
        ]
    })
}

/// 脱敏: 疑似密钥的片段替换为 [REDACTED](防 keys 经 tool_call/llm_error 事件落盘)
pub fn redact(s: &str) -> String {
    let mut out = s.to_string();
    for re in redact_res() {
        if re.captures_len() > 1 {
            out = re.replace_all(&out, "${1}[REDACTED]").into_owned();
        } else {
            out = re.replace_all(&out, "[REDACTED]").into_owned();
        }
    }
    out
}

/// tool_call 事件用参数摘要(≤200 字符 + 脱敏): 只给"干了什么"的轮廓, 不落全文
pub fn tool_summary(name: &str, args: &Value) -> String {
    let s = |k: &str| args[k].as_str().unwrap_or("");
    // 参数非法时 args = {"raw": 原始参数前 200 字}
    let text = if let Some(raw) = args["raw"].as_str() {
        format!("(invalid JSON) {}", raw)
    } else {
        match name {
            "shell" | "bash" => format!("cmd: {}", s("command")),
            "read_file" => format!("path: {} (offset {} limit {})", s("path"), args["offset"].as_u64().unwrap_or(1), args["limit"].as_u64().unwrap_or(400)),
            "write_file" => format!("path: {} ({} bytes)", s("path"), s("content").len()),
            "edit_file" => format!("path: {} (old {}B → new {}B{})", s("path"), s("old").len(), s("new").len(), if args["replace_all"].as_bool().unwrap_or(false) { ", replace_all" } else { "" }),
            "grep" => format!("pattern: {} @ {}", s("pattern"), args["path"].as_str().unwrap_or(".")),
            "web_search" => format!("query: {}", s("query")),
            "subtask" => format!("prompt: {}", s("prompt")),
            other => format!("{}: {}", other, args.to_string()),
        }
    };
    let mut out = redact(&text);
    if out.chars().count() > 200 {
        out = format!("{}...", out.chars().take(197).collect::<String>());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CUR 是进程级全局: 涉及上下文的测试必须串行
    static CUR_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn terminal_states() {
        assert!(is_terminal("done") && is_terminal("failed") && is_terminal("cancelled") && is_terminal("timeout"));
        assert!(!is_terminal("running") && !is_terminal("queued") && !is_terminal(""));
    }

    #[test]
    fn redact_masks_keys() {
        assert_eq!(redact("Authorization: Bearer abcdef123456789"), "Authorization: Bearer [REDACTED]");
        assert_eq!(redact("export OPENROUTER_API_KEY=sk-TESTING-0000-FAKE"), "export OPENROUTER_API_KEY=[REDACTED]");
        assert_eq!(redact("key: sk-abcdefghijklmnop rest"), "key: [REDACTED] rest");
        assert_eq!(redact("{\"token\": \"abcdefgh1234\"}"), "{\"token\": \"[REDACTED]\"}");
        assert_eq!(redact("ls -la && cat README.md"), "ls -la && cat README.md");
        // 不误伤: items-xxxx 不是 ms- key; tokens=5 不是 token=
        assert_eq!(redact("items-abcdefghijklmnopqrst"), "items-abcdefghijklmnopqrst");
        assert_eq!(redact("tokens=5"), "tokens=5");
    }

    #[test]
    fn tool_summary_shapes() {
        let v = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        let shell = tool_summary("shell", &v(r#"{"command":"curl -sS -H 'Authorization: Bearer abcdef123456' https://x.test"}"#));
        assert!(shell.starts_with("cmd: curl -sS") && shell.contains("[REDACTED]") && !shell.contains("abcdef123456"));
        let w = tool_summary("write_file", &v(r#"{"path":"a.txt","content":"一二三四五"}"#));
        assert_eq!(w, "path: a.txt (15 bytes)");
        let long = tool_summary("subtask", &v(&format!(r#"{{"prompt":"{}"}}"#, "x".repeat(500))));
        assert_eq!(long.chars().count(), 200);
        assert!(long.ends_with("..."));
        let bad = tool_summary("shell", &v(r#"{"command":42}"#));
        assert_eq!(bad, "cmd: ");
    }

    #[test]
    fn stop_context_cancel_and_deadline() {
        let _g = CUR_LOCK.lock().unwrap();
        assert_eq!(stop_reason(), None);
        // 不落盘上下文: 取消位与预算可用, 但不产生任务目录
        let id = format!("h-test-{}", now_ms());
        begin_task(&id, "p", None, 0, false);
        assert_eq!(stop_reason(), None);
        assert!(!tasks_root().join(&id).exists());
        assert!(request_cancel(&id));
        assert_eq!(stop_reason(), Some(Stop::Cancelled));
        assert!(is_cancelled());
        end_task("cancelled", None, None);
        assert_eq!(stop_reason(), None);
        assert!(!is_cancelled());
        // 预算到期 = Timeout(把截止时间拨到过去)
        begin_task("h-test-2", "p", None, 600, false);
        assert_eq!(stop_reason(), None);
        set_deadline_ms(now_ms() - 1);
        assert_eq!(stop_reason(), Some(Stop::Timeout));
        // 别的任务 id 的取消请求不生效
        assert!(!request_cancel("other-id"));
        assert_eq!(stop_reason(), Some(Stop::Timeout));
        end_task("timeout", None, None);
        assert_eq!(stop_reason(), None);
    }

    #[test]
    fn reconcile_marks_orphans() {
        let _g = CUR_LOCK.lock().unwrap();
        let root = std::env::temp_dir().join(format!("fh-reconcile-{}-{}", std::process::id(), now_ms()));
        let mk = |id: &str, state: &str| {
            let d = root.join(id);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("status.json"), json!({"task_id": id, "state": state, "seq": 3}).to_string()).unwrap();
        };
        mk("t-a", "running");
        mk("t-b", "queued");
        mk("t-c", "done");
        mk("t-d", "failed");
        assert_eq!(reconcile_orphans(&root), (1, 1));
        for id in ["t-a", "t-b"] {
            let st = read_status(&root.join(id)).unwrap();
            assert_eq!(st["state"], "failed");
            assert_eq!(st["interrupted"], true);
            assert!(st["error"].as_str().unwrap().contains("resubmit"));
        }
        assert_eq!(read_status(&root.join("t-c")).unwrap()["state"], "done");
        // running 的补了 task_end 事件(seq 接续), queued 的没有事件文件
        let ev = fs::read_to_string(root.join("t-a").join("events.jsonl")).unwrap();
        assert!(ev.contains("\"seq\":4") && ev.contains("task_end"));
        assert!(!root.join("t-b").join("events.jsonl").exists());
        // 再跑一遍不重复计数
        assert_eq!(reconcile_orphans(&root), (0, 0));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_relative_paths() {
        let _g = CUR_LOCK.lock().unwrap();
        // 无任务上下文: 原样
        assert_eq!(resolve_path("a/b.txt"), PathBuf::from("a/b.txt"));
        assert_eq!(resolve_path("C:/abs/x.txt"), PathBuf::from("C:/abs/x.txt"));
        // 有上下文: 相对路径挂到任务工作目录, 绝对路径不动
        begin_task("h-test-3", "p", Some(Path::new("C:/fh-wd")), 0, false);
        assert_eq!(resolve_path("a/b.txt"), PathBuf::from("C:/fh-wd/a/b.txt"));
        assert_eq!(resolve_path("C:/abs/x.txt"), PathBuf::from("C:/abs/x.txt"));
        end_task("done", None, None);
    }
}
