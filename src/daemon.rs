// daemon.rs — 常驻守护进程(v0.6.5): A2A 控制面 + GUI 底座
// 端口: 127.0.0.1 固定优先 8412→8430 兜底; 发现: ~/.freehand/daemon.json {pid,port,token,last_beat_ms,version}
// 队列: 串行+排队; 每任务独立工作目录(默认 ~/.freehand/work/<id>) + 墙钟预算 + 每任务重载配置/密钥
// 生命周期: 启动对账孤儿(running/queued→failed, 绝不自动重跑) / 关停=写终态+杀进程树+立即 exit(0)
// 事件: events.rs 落盘; 取消: 协作位, LLM 调用与工具执行处即时抢占(≤250ms)
// API(全部要求 X-Freehand-Token): POST /api/task {prompt, workdir?, max_seconds?} | GET/DELETE /api/task/<id>
//   GET /api/tasks | GET /api/heartbeat | GET /api/events/<id>?since=N | GET/POST /api/config | POST /api/shutdown
use crate::events;
use crate::router::RouterState;
use crate::tools;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PORT_BASE: u16 = 8412;
const PORT_MAX: u16 = 8430;
const STALE_MS: u64 = 60_000; // daemon.json 心跳超过此值视为陈旧(实例死亡)
const STUCK_MS: u64 = 90_000; // 事件静默超过此值提示 stuck_hint
const SHUTDOWN_NOTE: &str = "interrupted: daemon stopped before this queued task started; resubmit to retry";

/// 一个排队/运行中的任务
#[derive(Clone)]
pub struct Job {
    id: String,
    prompt: String,
    workdir: Option<PathBuf>, // None = 默认沙箱 ~/.freehand/work/<id>
    max_seconds: Option<u64>, // None = 配置默认 task_timeout_s; Some(0) = 不限
    session_id: String,       // ctlplane: 会话续接键; 未指定时每任务独立(同 id, 行为不变)
}

pub struct Shared {
    pub queue: Mutex<VecDeque<Job>>,
    pub current: Mutex<Option<String>>, // 正在运行的任务
    pub token: String,
    pub port: u16,
    pub shutdown: AtomicBool,
    pub id_seq: AtomicU32,
    pub reconciled: Mutex<(usize, usize)>, // 启动对账: (running, queued)
}

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}
fn daemon_json() -> PathBuf {
    home().join(".freehand").join("daemon.json")
}

fn write_daemon_json(port: u16, token: &str) {
    let _ = std::fs::create_dir_all(home().join(".freehand"));
    let v = json!({
        "pid": std::process::id(), "port": port, "token": token,
        "version": env!("CARGO_PKG_VERSION"), "protocol_version": "0.1",
        "started_ms": events::now_ms(), "last_beat_ms": events::now_ms(),
    });
    let _ = std::fs::write(daemon_json(), serde_json::to_string_pretty(&v).unwrap_or_default());
}

/// 已有存活 daemon? (daemon.json 心跳新鲜 = 存活)
fn live_daemon() -> Option<Value> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(daemon_json()).ok()?).ok()?;
    let beat = v.get("last_beat_ms")?.as_u64()?;
    if events::now_ms().saturating_sub(beat) < STALE_MS {
        Some(v)
    } else {
        None
    }
}

pub async fn run() {
    // 单实例: 已有新鲜 daemon.json → 退出(ctl up 靠此幂等)
    if let Some(old) = live_daemon() {
        println!("[daemon] 已有实例在跑 pid={} port={} — 本次退出", old["pid"], old["port"]);
        std::process::exit(9);
    }
    let mut bound: Option<(TcpListener, u16)> = None;
    for p in PORT_BASE..=PORT_MAX {
        if let Ok(l) = TcpListener::bind(("127.0.0.1", p)) {
            bound = Some((l, p));
            break;
        }
    }
    let (listener, port) = match bound {
        Some(x) => x,
        None => {
            eprintln!("[daemon] {}-{} 全部端口被占, 退出", PORT_BASE, PORT_MAX);
            std::process::exit(8);
        }
    };
    // token: 毫秒 + pid + 纳秒 + 栈地址 混淆(只守 127.0.0.1 回环, 不追求密码学强度)
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let stack = &nanos as *const u64 as usize as u64;
    let token = format!("{:016x}", (events::now_ms() as u64).rotate_left(17)
        ^ ((std::process::id() as u64) << 23)
        ^ nanos.wrapping_mul(0x9e3779b97f4a7c15)
        ^ stack.rotate_left(3));
    write_daemon_json(port, &token);
    println!("[daemon] v{} 已启动 127.0.0.1:{} (pid {})", env!("CARGO_PKG_VERSION"), port, std::process::id());

    let shared = Arc::new(Shared {
        queue: Mutex::new(VecDeque::new()),
        current: Mutex::new(None),
        token,
        port,
        shutdown: AtomicBool::new(false),
        id_seq: AtomicU32::new(1),
        reconciled: Mutex::new((0, 0)),
    });

    // 启动对账: 上一实例遗留的 running/queued → failed(interrupted)。绝不自动重跑
    let rec = events::reconcile_orphans(&events::tasks_root());
    *shared.reconciled.lock().unwrap() = rec;
    if rec.0 + rec.1 > 0 {
        println!("[daemon] 对账: 上一实例遗留 running {} 个 / queued {} 个 → 已标记 failed(interrupted), 未自动重跑", rec.0, rec.1);
    }

    // MCP server(与无头模式同一条注册路径; mcpServers 改动需重启 daemon 生效)
    {
        let cfg = crate::config::load_config_full();
        let (c, t) = crate::mcp::init_from_config(&cfg).await;
        if c > 0 {
            println!("[mcp] {} 个 server / {} 个工具已注册", c, t);
        }
    }

    // 心跳线程: 每 5s 刷新 daemon.json last_beat_ms
    {
        let shared = shared.clone();
        std::thread::spawn(move || loop {
            if shared.shutdown.load(Ordering::Relaxed) {
                break;
            }
            if let Ok(mut v) = read_daemon_json() {
                v["last_beat_ms"] = json!(events::now_ms());
                let _ = std::fs::write(daemon_json(), serde_json::to_string_pretty(&v).unwrap_or_default());
            }
            std::thread::sleep(Duration::from_secs(5));
        });
    }

    // 串行 worker: 取队首任务 → run_job → 终态已落盘 → 下一个
    {
        let shared = shared.clone();
        tokio::spawn(async move {
            let mut state = RouterState::load();
            loop {
                let job = shared.queue.lock().unwrap().pop_front();
                let Some(job) = job else {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    continue;
                };
                run_job(&shared, &mut state, job).await;
            }
        });
    }

    // accept 循环(std 线程, 非阻塞轮询; shutdown 在 handler 内同步收尾并 exit)
    listener.set_nonblocking(true).ok();
    loop {
        match listener.accept() {
            Ok((s, _)) => {
                let shared = shared.clone();
                std::thread::spawn(move || handle_conn(s, shared));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(150)),
        }
    }
}

/// 跑一个任务: 重载配置/密钥 → 建上下文 → run_loop → 终态落盘 → 遥测/钩子
async fn run_job(shared: &Arc<Shared>, state: &mut RouterState, job: Job) {
    *shared.current.lock().unwrap() = Some(job.id.clone());
    // 每任务重载: /api/config 改过 key 后"新任务生效"才名副其实
    crate::load_keys_env(true);
    let cfg = crate::config::load_config_full();
    let budget = job.max_seconds.unwrap_or(cfg.task_timeout_s);
    let workdir = job.workdir.clone();
    let mut sess = match crate::session::Session::named(&home(), &format!("sess-{}", job.session_id)) {
        Ok(s) => s,
        Err(e) => {
            events::begin_task(&job.id, &job.prompt, workdir.as_deref(), budget, true);
            events::end_task("failed", None, Some(&format!("session: {}", e)));
            *shared.current.lock().unwrap() = None;
            return;
        }
    };
    sess.push(json!({"type": "message", "role": "user",
        "content": [{"type": "input_text", "text": job.prompt.clone()}]}));
    sess.push(json!({"type": "message", "role": "user",
        "content": [{"type": "input_text", "text": "[framework note] If this task involves multiple steps, FIRST create plan.md listing every step, then work through them one by one — updating plan.md (mark done items) as you go. The task is only complete when every plan item is done. Simple single-step tasks may skip this."}]}));
    sess.save().ok();
    events::begin_task(&job.id, &job.prompt, workdir.as_deref(), budget, true);
    let outcome = crate::run_loop(&cfg, &mut sess, state, cfg.max_turns, true).await;
    let (final_state, err): (String, Option<String>) = match outcome.status.as_str() {
        "done" => ("done".into(), None),
        "cancelled" => ("cancelled".into(), None),
        "timeout" => ("timeout".into(), None),
        s => ("failed".into(), Some(format!("exit: {}", s))),
    };
    events::end_task(&final_state, Some(&outcome), err.as_deref());

    // 与无头模式对齐的收尾: 遥测(--report 才看得到 daemon 任务) / on_task_done 钩子
    // ntfy 默认关: agent 批量投递会刷屏, FREEHAND_NTFY=1 显式开
    let stat = crate::ops::TaskStat {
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
        prompt: job.prompt.clone(),
    };
    crate::ops::record_telemetry("daemon", &stat);
    if std::env::var("FREEHAND_NTFY").map(|v| v == "1").unwrap_or(false) {
        crate::ops::notify_ntfy(&job.prompt, &outcome.status, outcome.calls).await;
    }
    if let Some(cmd) = &cfg.hooks.on_task_done {
        crate::ops::run_hook(cmd, vec![
            ("FREEHAND_STATUS", outcome.status.clone()),
            ("FREEHAND_FILES", sess.changed_files.join(",")),
        ], "on_task_done").await;
    }
    *shared.current.lock().unwrap() = None;
}

/// 关停收尾: 先杀在跑的 shell/subtask 进程树(父进程还活着才找得到子孙), 再给运行中/排队中的任务
/// 写终态, 摘牌后立即 exit(0) —— 不依赖 runtime drop: 卡住的阻塞线程会让 drop 永不返回(僵尸根因)
fn shutdown_finalize(shared: &Arc<Shared>) -> ! {
    shared.shutdown.store(true, Ordering::Relaxed);
    let killed = tools::shutdown_kill_all();
    let running = events::interrupt_current("daemon shutdown");
    let queued: Vec<Job> = shared.queue.lock().unwrap().drain(..).collect();
    for j in &queued {
        events::finish_task_dir(&j.id, "failed", SHUTDOWN_NOTE);
    }
    let _ = std::fs::remove_file(daemon_json());
    println!(
        "[daemon] 已关闭(running_interrupted={} queued_cancelled={} process_trees_killed={})",
        running, queued.len(), killed
    );
    std::process::exit(0);
}

fn read_daemon_json() -> Result<Value, String> {
    serde_json::from_str(&std::fs::read_to_string(daemon_json()).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())
}

struct Req {
    method: String,
    path: String,
    query: String,
    body: String,
    token: String,
}

fn handle_conn(mut s: TcpStream, shared: Arc<Shared>) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        match s.read(&mut tmp) {
            Ok(0) => {
                header_end = buf.len();
                break;
            }
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => return,
        }
        if let Some(pos) = find_subseq(&buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
            let clen = head
                .to_lowercase()
                .lines()
                .find(|l| l.starts_with("content-length:"))
                .and_then(|l| l.split(':').nth(1))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= pos + 4 + clen {
                header_end = pos + 4 + clen;
                break;
            }
        }
        if buf.len() > (1 << 20) {
            return;
        }
    }
    let text = String::from_utf8_lossy(&buf).to_string();
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };
    let token = lines
        .find_map(|l| {
            if l.to_lowercase().starts_with("x-freehand-token:") {
                Some(l.split(':').nth(1).unwrap_or("").trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_default();
    let body_start = find_subseq(&buf, b"\r\n\r\n").map(|p| p + 4).unwrap_or(header_end);
    let body = buf
        .get(body_start..header_end.min(buf.len()))
        .map(|b| String::from_utf8_lossy(b).to_string())
        .unwrap_or_default();
    let req = Req { method, path, query, body, token };

    if req.token != shared.token {
        return respond(&mut s, 401, &json!({"error": "unauthorized (token mismatch)"}));
    }
    let segs: Vec<&str> = req.path.trim_start_matches('/').split('/').collect();
    // 关停: 先把响应发回去, 再同步收尾退出(否则 exit 可能抢在响应前头)
    if req.method == "POST" && segs.as_slice() == ["api", "shutdown"] {
        respond(&mut s, 200, &json!({"ok": true, "bye": true}));
        shutdown_finalize(&shared);
    }
    let r = match (req.method.as_str(), segs.as_slice()) {
        ("POST", ["api", "task"]) => api_task(&req, &shared),
        ("GET", ["api", "task", id]) => api_task_status(id),
        ("DELETE", ["api", "task", id]) => api_task_cancel(id, &shared),
        ("GET", ["api", "tasks"]) => api_tasks(),
        ("GET", ["api", "heartbeat"]) => api_heartbeat(&shared),
        ("GET", ["api", "events", id]) => api_events(id, &req.query),
        ("GET", ["api", "config"]) => api_config_get(),
        ("POST", ["api", "config"]) => api_config_set(&req),
        _ => err(404, "not found"),
    };
    match r {
        Ok((code, body)) => respond(&mut s, code, &body),
        Err((code, body)) => respond(&mut s, code, &body),
    }
}

fn respond(s: &mut TcpStream, code: u16, body: &Value) {
    let b = serde_json::to_string(body).unwrap_or_default();
    let _ = write!(
        s,
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        code,
        if code < 400 { "OK" } else { "ERR" },
        b.len(),
        b
    );
    let _ = s.flush();
}

fn ok(code: u16, v: Value) -> Result<(u16, Value), (u16, Value)> {
    Ok((code, v))
}
fn err(code: u16, msg: &str) -> Result<(u16, Value), (u16, Value)> {
    Err((code, json!({"error": msg})))
}

fn api_task(req: &Req, shared: &Arc<Shared>) -> Result<(u16, Value), (u16, Value)> {
    let v: Value = serde_json::from_str(req.body.trim())
        .map_err(|_| (400, json!({"error": "body must be JSON {\"prompt\": ..., \"workdir\"?: ..., \"max_seconds\"?: ..., \"session_id\"?: ...}"})))?;
    let prompt = v["prompt"].as_str().unwrap_or("").trim().to_string();
    if prompt.is_empty() {
        return err(400, "prompt is required");
    }
    let max_seconds = match v.get("max_seconds") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => Some(n.as_u64().ok_or((400, json!({"error": "max_seconds must be a non-negative integer (seconds; 0 = unlimited)"})))?),
        Some(_) => return Err((400, json!({"error": "max_seconds must be a non-negative integer (seconds; 0 = unlimited)"}))),
    };
    let workdir = match v.get("workdir") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let p = PathBuf::from(s.trim());
            if !p.is_absolute() {
                return Err((400, json!({"error": "workdir must be an absolute path", "workdir": s})));
            }
            if !p.is_dir() {
                return Err((400, json!({"error": "workdir does not exist", "workdir": s})));
            }
            Some(p)
        }
        Some(_) => return Err((400, json!({"error": "workdir must be a string (absolute path)"}))),
    };
    let n = shared.id_seq.fetch_add(1, Ordering::Relaxed);
    let id = format!("t-{:x}-{:03x}", events::now_ms(), n & 0xfff);
    let session_id = match v.get("session_id").and_then(|x| x.as_str()) {
        Some(s) if !s.is_empty() && s.len() <= 80 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') => s.to_string(),
        Some(_) => return err(400, "session_id must be 1-80 ASCII letters, digits, '-' or '_'"),
        None => format!("chat-{}", id),
    };
    let workdir_display = match &workdir {
        Some(p) => p.display().to_string(),
        None => events::work_root().join(&id).display().to_string(),
    };
    shared.queue.lock().unwrap().push_back(Job { id: id.clone(), prompt: prompt.clone(), workdir, max_seconds, session_id: session_id.clone() });
    // 排队即落 status.json: 排队任务也有可查状态(404 只留给真正不存在的 id)
    {
        let dir = events::tasks_root().join(&id);
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(
            dir.join("status.json"),
            serde_json::to_string_pretty(&json!({
                "task_id": id, "prompt": prompt.chars().take(200).collect::<String>(),
                "state": "queued", "terminal": false, "phase": "queued",
                "queued_ms": events::now_ms(), "last_event_ms": events::now_ms(),
                "workdir": workdir_display, "max_seconds": max_seconds, "session_id": session_id,
            }))
            .unwrap_or_default(),
        );
    }
    let pos = shared.queue.lock().unwrap().len();
    // 会话键持久一份: 运行/终态期间 status.json 被 events 重写也不丢 session_id
    let _ = std::fs::write(events::tasks_root().join(&id).join("session.txt"), &session_id);
    ok(200, json!({"task_id": id, "state": "queued", "queue_pos": pos, "workdir": workdir_display, "max_seconds": max_seconds, "session_id": session_id}))
}

fn api_task_status(id: &str) -> Result<(u16, Value), (u16, Value)> {
    match events::read_task_status(id) {
        Some(mut st) => {
            let state = st["state"].as_str().unwrap_or("").to_string();
            if st.get("session_id").is_none() {
                if let Ok(sid) = std::fs::read_to_string(events::tasks_root().join(id).join("session.txt")) {
                    let sid = sid.trim();
                    if !sid.is_empty() { st["session_id"] = json!(sid); }
                }
            }
            st["terminal"] = json!(events::is_terminal(&state));
            if state == "running" {
                let age = events::now_ms().saturating_sub(st["last_event_ms"].as_u64().unwrap_or(0));
                st["event_age_ms"] = json!(age);
                st["stuck_hint"] = json!(age > STUCK_MS);
                st["cancel_requested"] = json!(events::is_cancelled());
            }
            ok(200, st)
        }
        None => err(404, "task not found"),
    }
}

fn api_task_cancel(id: &str, shared: &Arc<Shared>) -> Result<(u16, Value), (u16, Value)> {
    {
        let mut q = shared.queue.lock().unwrap();
        let before = q.len();
        q.retain(|j| j.id != id);
        if q.len() != before {
            let dir = events::tasks_root().join(id);
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(
                dir.join("status.json"),
                serde_json::to_string_pretty(&json!({
                    "task_id": id, "state": "cancelled", "terminal": true, "phase": "queued-removed",
                    "last_event_ms": events::now_ms(),
                }))
                .unwrap_or_default(),
            );
            return ok(200, json!({"ok": true, "mode": "queued-removed"}));
        }
    }
    if events::request_cancel(id) {
        return ok(200, json!({"ok": true, "mode": "running-cancel-requested",
            "note": "停止信号已置位: 运行中的 LLM 调用/工具 1 秒内被中止(进程树一并杀掉), 终态 = cancelled"}));
    }
    if events::read_task_status(id).is_some() {
        return err(409, "task already finished");
    }
    err(404, "task not found")
}

fn api_tasks() -> Result<(u16, Value), (u16, Value)> {
    let root = events::tasks_root();
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&root) {
        let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| e.path());
        for e in entries {
            if e.path().is_dir() {
                if let Ok(st) = events::read_status(&e.path()) {
                    out.push(st);
                }
            }
        }
    }
    ok(200, json!({"tasks": out, "count": out.len()}))
}

fn api_heartbeat(shared: &Arc<Shared>) -> Result<(u16, Value), (u16, Value)> {
    let running = shared.current.lock().unwrap().clone();
    let rec = *shared.reconciled.lock().unwrap();
    ok(200, json!({
        "alive": true, "version": env!("CARGO_PKG_VERSION"), "pid": std::process::id(), "port": shared.port,
        "now_ms": events::now_ms(),
        "queue_len": shared.queue.lock().unwrap().len(),
        "current_task": running,
        "reconciled_at_startup": {"running": rec.0, "queued": rec.1},
        "protocol_version": "0.1",
        "capabilities": ["events.since", "events.jsonl", "cancel.immediate", "cancel.tree-kill",
                         "sandbox.workdir", "sessions", "config.api", "reconciliation"],
    }))
}

fn api_events(id: &str, query: &str) -> Result<(u16, Value), (u16, Value)> {
    let since: u64 = query
        .split('&')
        .find(|p| p.starts_with("since="))
        .and_then(|p| p[6..].parse().ok())
        .unwrap_or(0);
    let dir = events::tasks_root().join(id);
    if !dir.exists() {
        return err(404, "task not found");
    }
    let text = std::fs::read_to_string(dir.join("events.jsonl")).unwrap_or_default();
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| {
            l.parse::<Value>()
                .ok()
                .and_then(|v| v["seq"].as_u64())
                .map(|s| s >= since)
                .unwrap_or(false)
        })
        .collect();
    let state = events::read_status(&dir).ok().and_then(|s| s["state"].as_str().map(String::from));
    ok(200, json!({"task_id": id, "state": state, "count": lines.len(), "events": lines.join("\n")}))
}

fn api_config_get() -> Result<(u16, Value), (u16, Value)> {
    let p = home().join(".freehand").join("keys.env");
    let mut keys = Vec::new();
    if let Ok(t) = std::fs::read_to_string(&p) {
        for l in t.lines() {
            if let Some((k, v)) = l.split_once('=') {
                if k.starts_with('#') || v.is_empty() {
                    continue;
                }
                let shown: String = v.chars().take(6).collect();
                keys.push(json!({"key": k, "value_masked": format!("{}***", shown), "len": v.len()}));
            }
        }
    }
    ok(200, json!({"keys_env": p.display().to_string(), "keys": keys}))
}

fn api_config_set(req: &Req) -> Result<(u16, Value), (u16, Value)> {
    const ALLOWED: [&str; 8] = [
        "OPENROUTER_API_KEY", "MODELSCOPE_API_TOKEN", "SILICONFLOW_API_KEY", "ARK_API_KEY",
        "STRONG_BASE", "STRONG_MODEL", "STRONG_API_KEY", "KEENABLE_API_KEY",
    ];
    let v: Value = serde_json::from_str(req.body.trim())
        .map_err(|_| (400, json!({"error": "body must be JSON {\"key\":..., \"value\":...}"})))?;
    let key = v["key"].as_str().unwrap_or("").to_string();
    let value = v["value"].as_str().unwrap_or("").to_string();
    if !ALLOWED.contains(&key.as_str()) {
        return Err((400, json!({"error": "key not allowed", "allowed": ALLOWED})));
    }
    let p = home().join(".freehand").join("keys.env");
    let mut lines: Vec<String> = std::fs::read_to_string(&p)
        .map(|t| t.lines().map(|s| s.to_string()).filter(|l| !l.starts_with(&format!("{}=", key))).collect())
        .unwrap_or_else(|_| {
            vec![
                "# freehand-rs 密钥配置".into(),
                "# 注意: 本文件含密钥, 请勿外传、勿提交到任何仓库".into(),
            ]
        });
    lines.push(format!("{}={}", key, value));
    std::fs::create_dir_all(p.parent().unwrap()).ok();
    std::fs::write(&p, lines.join("\n") + "\n").map_err(|e| (500, json!({"error": format!("write: {}", e)})))?;
    ok(200, json!({"ok": true, "key": key, "note": "下一个任务开始时生效(每个任务启动前重载配置); 运行中任务不变"}))
}

fn find_subseq(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}
