// ctl.rs — agent 控制面客户端(v0.6.5): 读 daemon.json → HTTP → 单个 JSON + 语义退出码
// 退出码契约: 0=成功 1=任务失败/被取消/超预算 2=daemon不可达 3=等待超时(任务仍在跑) 4=用法/找不到 5=门禁拦截(保留)
// stdout 恒为单个 JSON(可管道直解析); 过程性信息(提交回执)走 stderr
use clap::Subcommand;
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Subcommand, Debug)]
pub enum Ctl {
    /// 提交任务(异步返回 task_id); --wait 阻塞到终态
    Submit {
        /// 任务提示词
        #[arg(short = 'p')]
        prompt: String,
        /// 阻塞到终态(stdout 输出终态 JSON; 提交回执走 stderr)
        #[arg(long)]
        wait: bool,
        /// --wait 最长等待秒数(到点退出码 3, 任务不受影响)
        #[arg(long, default_value_t = 1800)]
        timeout_s: u64,
        /// 每任务墙钟预算(秒): 到点任务终止, 终态 timeout; 0=不限, 缺省=配置 task_timeout_s(1800)
        #[arg(long, value_name = "SECONDS")]
        max_seconds: Option<u64>,
        /// 任务工作目录(绝对路径, 须已存在); 缺省=每任务独立沙箱 ~/.freehand/work/<task_id>
        #[arg(long, value_name = "DIR")]
        workdir: Option<String>,
    },
    /// 任务状态快照(含 terminal/event_age_ms/stuck_hint)
    Status { id: String },
    /// 事件流跟踪(JSONL, 轮询)
    Tail {
        id: String,
        #[arg(long, default_value_t = 0)]
        since: u64,
        #[arg(long, default_value_t = true)]
        follow: bool,
    },
    /// 阻塞等待任务到终态
    Wait {
        id: String,
        #[arg(long, default_value_t = 1800)]
        timeout_s: u64,
    },
    /// 任务列表
    List,
    /// 取消任务(运行中=1 秒内中止并杀进程树, 排队中=直接移除)
    Cancel { id: String },
    /// 守护进程心跳
    Heartbeat,
    /// 拉起守护进程(幂等)
    Up,
    /// 关闭守护进程(运行中/排队中的任务标记 interrupted)
    Down,
}

fn daemon_json() -> std::path::PathBuf {
    dirs::home_dir().unwrap_or_default().join(".freehand").join("daemon.json")
}

fn daemon_info() -> Option<(u16, String)> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(daemon_json()).ok()?).ok()?;
    let beat = v.get("last_beat_ms")?.as_u64()?;
    let fresh = now_ms().saturating_sub(beat) < 60_000;
    if fresh {
        Some((v["port"].as_u64()? as u16, v["token"].as_str()?.to_string()))
    } else {
        None
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

async fn call(method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value), String> {
    let (port, token) = daemon_info().ok_or("daemon down")?;
    let client = crate::router::http_noproxy();
    let url = format!("http://127.0.0.1:{}{}", port, path);
    let mut last_err = String::new();
    for _attempt in 0..2 {
        let mut r = client
            .request(reqwest::Method::from_bytes(method.as_bytes()).unwrap(), &url)
            .header("X-Freehand-Token", &token)
            .timeout(Duration::from_secs(30));
        if let Some(b) = body {
            r = r.json(b);
        }
        match r.send().await {
            Ok(resp) => {
                let code = resp.status().as_u16();
                let text = resp.text().await.map_err(|e| format!("read: {}", e))?;
                let v: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text}));
                return Ok((code, v));
            }
            Err(e) => {
                last_err = format!("request: {}", e);
                std::thread::sleep(Duration::from_millis(300)); // 本机回环, 一次重试足够
            }
        }
    }
    Err(last_err)
}

/// 拉起守护进程(分离进程)并等待就绪
fn spawn_daemon() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    #[cfg(windows)]
    spawn_detached_windows(&exe)?;
    #[cfg(not(windows))]
    {
        use std::os::unix::process::CommandExt;
        let _ = std::process::Command::new(exe)
            .arg("--daemon")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    for _ in 0..40 {
        if daemon_info().is_some() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err("daemon did not become ready in 10s".into())
}

/// Windows 分离拉起: 自写 CreateProcessW + PROC_THREAD_ATTRIBUTE_HANDLE_LIST(句柄白名单)
/// std 默认 bInheritHandles=TRUE 会把调用方所有可继承句柄(管道/文件)全漏给 daemon:
/// `ctl up | jq` 或 Python capture_output 因此永远等不到 EOF。白名单后子进程只拿到 3 个 NUL 句柄
#[cfg(windows)]
fn spawn_detached_windows(exe: &std::path::Path) -> Result<(), String> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    type HANDLE = *mut c_void;
    #[repr(C)]
    #[allow(non_snake_case)] // Win32 ABI 字段名原样保留
    struct SECURITY_ATTRIBUTES {
        nLength: u32,
        lpSecurityDescriptor: *mut c_void,
        bInheritHandle: i32,
    }
    #[repr(C)]
    #[allow(non_snake_case)] // Win32 ABI 字段名原样保留
    struct STARTUPINFOW {
        cb: u32,
        lpReserved: *mut u16,
        lpDesktop: *mut u16,
        lpTitle: *mut u16,
        dwX: u32,
        dwY: u32,
        dwXSize: u32,
        dwYSize: u32,
        dwXCountChars: u32,
        dwYCountChars: u32,
        dwFillAttribute: u32,
        dwFlags: u32,
        wShowWindow: u16,
        cbReserved2: u16,
        lpReserved2: *mut u8,
        hStdInput: HANDLE,
        hStdOutput: HANDLE,
        hStdError: HANDLE,
    }
    #[repr(C)]
    #[allow(non_snake_case)] // Win32 ABI 字段名原样保留
    struct STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW,
        lpAttributeList: *mut c_void,
    }
    #[repr(C)]
    #[allow(non_snake_case)] // Win32 ABI 字段名原样保留
    struct PROCESS_INFORMATION {
        hProcess: HANDLE,
        hThread: HANDLE,
        dwProcessId: u32,
        dwThreadId: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        // CreateFileW 7 个参数一个不能少: 漏掉 dwShareMode 会让 OPEN_EXISTING 被当成 SECURITY_ATTRIBUTES 指针解引用 → 访问违例(实测踩过)
        fn CreateFileW(name: *const u16, access: u32, share: u32, sa: *const SECURITY_ATTRIBUTES, disposition: u32, flags: u32, template: HANDLE) -> HANDLE;
        fn CreateProcessW(app: *const u16, cmd: *mut u16, pa: *const SECURITY_ATTRIBUTES, ta: *const SECURITY_ATTRIBUTES, inherit: i32, flags: u32, env: *const c_void, dir: *const u16, si: *mut STARTUPINFOEXW, pi: *mut PROCESS_INFORMATION) -> i32;
        fn InitializeProcThreadAttributeList(list: *mut c_void, count: u32, flags: u32, size: *mut usize) -> i32;
        fn UpdateProcThreadAttribute(list: *mut c_void, flags: u32, attribute: usize, value: *mut c_void, size: usize, prev: *mut c_void, ret: *mut usize) -> i32;
        fn DeleteProcThreadAttributeList(list: *mut c_void);
        fn CloseHandle(h: HANDLE) -> i32;
    }
    const STARTF_USESTDHANDLES: u32 = 0x100;
    const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_UNICODE_ENVIRONMENT: u32 = 0x400;
    const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_EXISTING: u32 = 3;

    let invalid: HANDLE = usize::MAX as HANDLE;
    // 子进程三路 stdio 全指向 NUL, 且必须在白名单里(可继承)
    let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: std::ptr::null_mut(), bInheritHandle: 1 };
    let nul: Vec<u16> = std::ffi::OsStr::new("NUL").encode_wide().chain(std::iter::once(0)).collect();
    // 三路 stdio 必须是三个**不同**的 NUL 句柄: 白名单里出现重复句柄 → CreateProcess 报 87 参数错误(探针实测)
    let open_nul = || unsafe { CreateFileW(nul.as_ptr(), GENERIC_READ | GENERIC_WRITE, 3 /*FILE_SHARE_READ|WRITE*/, &sa, OPEN_EXISTING, 0x80 /*FILE_ATTRIBUTE_NORMAL*/, std::ptr::null_mut()) };
    let nul_h: [HANDLE; 3] = [open_nul(), open_nul(), open_nul()];
    if nul_h.iter().any(|h| *h == invalid) {
        let e = std::io::Error::last_os_error();
        for h in nul_h {
            unsafe { CloseHandle(h); }
        }
        return Err(format!("open NUL failed: {}", e));
    }
    let mut handles: [HANDLE; 3] = nul_h;
    // 属性列表缓冲区(指针宽度对齐): 先问大小, 再正式初始化
    let mut size = 0usize;
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size); }
    if size == 0 {
        for h in nul_h {
            unsafe { CloseHandle(h); }
        }
        return Err(format!("InitializeProcThreadAttributeList(size) failed: {}", std::io::Error::last_os_error()));
    }
    let mut buf: Vec<usize> = vec![0; size.div_ceil(std::mem::size_of::<usize>())];
    let list = buf.as_mut_ptr() as *mut c_void;
    let ok_init = unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) } != 0;
    let ok_upd = ok_init
        && unsafe {
            UpdateProcThreadAttribute(list, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, handles.as_mut_ptr() as *mut c_void, std::mem::size_of::<[HANDLE; 3]>(), std::ptr::null_mut(), std::ptr::null_mut())
        } != 0;
    // 命令行: "<exe>" --daemon
    let mut cmd: Vec<u16> = Vec::new();
    cmd.push(b'"' as u16);
    cmd.extend(exe.as_os_str().encode_wide());
    cmd.push(b'"' as u16);
    cmd.extend(" --daemon".encode_utf16());
    cmd.push(0);
    let mut si = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOEXW>() as u32,
            lpReserved: std::ptr::null_mut(),
            lpDesktop: std::ptr::null_mut(),
            lpTitle: std::ptr::null_mut(),
            dwX: 0,
            dwY: 0,
            dwXSize: 0,
            dwYSize: 0,
            dwXCountChars: 0,
            dwYCountChars: 0,
            dwFillAttribute: 0,
            dwFlags: STARTF_USESTDHANDLES,
            wShowWindow: 0,
            cbReserved2: 0,
            lpReserved2: std::ptr::null_mut(),
            hStdInput: nul_h[0],
            hStdOutput: nul_h[1],
            hStdError: nul_h[2],
        },
        lpAttributeList: list,
    };
    let mut pi = PROCESS_INFORMATION { hProcess: std::ptr::null_mut(), hThread: std::ptr::null_mut(), dwProcessId: 0, dwThreadId: 0 };
    // inherit=TRUE + 句柄白名单: 只有名单里的句柄被继承, 调用方的管道/文件句柄不再外漏
    let created = ok_upd
        && unsafe {
            CreateProcessW(std::ptr::null(), cmd.as_mut_ptr(), std::ptr::null(), std::ptr::null(), 1, EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT, std::ptr::null(), std::ptr::null(), &mut si, &mut pi)
        } != 0;
    let os_err = std::io::Error::last_os_error();
    if ok_init {
        unsafe { DeleteProcThreadAttributeList(list); }
    }
    if created {
        unsafe { CloseHandle(pi.hThread); CloseHandle(pi.hProcess); }
    }
    for h in nul_h {
        unsafe { CloseHandle(h); }
    }
    if created {
        Ok(())
    } else {
        Err(format!("CreateProcess failed: {}", os_err))
    }
}

fn ensure_daemon() -> Result<(), i32> {
    if daemon_info().is_some() {
        return Ok(());
    }
    if let Err(e) = spawn_daemon() {
        println!("{}", json!({"error": "daemon down and auto-start failed", "detail": e}));
        return Err(2);
    }
    Ok(())
}

pub async fn dispatch(c: Ctl) -> i32 {
    match c {
        Ctl::Heartbeat => match call("GET", "/api/heartbeat", None).await {
            Ok((200, v)) => {
                println!("{}", v);
                0
            }
            _ => {
                println!("{}", json!({"alive": false, "error": "daemon down"}));
                2
            }
        },
        Ctl::Up => match ensure_daemon() {
            Ok(()) => {
                let _ = call("GET", "/api/heartbeat", None).await.map(|(_, v)| println!("{}", v));
                0
            }
            Err(e) => e,
        },
        Ctl::Down => match call("POST", "/api/shutdown", None).await {
            Ok((200, v)) => {
                println!("{}", v);
                0
            }
            _ => {
                println!("{}", json!({"error": "daemon down"}));
                2
            }
        },
        Ctl::Submit { prompt, wait, timeout_s, max_seconds, workdir } => {
            if let Err(e) = ensure_daemon() {
                return e;
            }
            let mut body = json!({"prompt": prompt});
            if let Some(m) = max_seconds {
                body["max_seconds"] = json!(m);
            }
            if let Some(w) = workdir {
                body["workdir"] = json!(w);
            }
            match call("POST", "/api/task", Some(&body)).await {
                Ok((200, v)) => {
                    let id = v["task_id"].as_str().unwrap_or("").to_string();
                    if !wait {
                        println!("{}", v);
                        return 0;
                    }
                    eprintln!("{}", v); // 提交回执(含 task_id)走 stderr: stdout 留给终态那一个 JSON
                    wait_loop(&id, timeout_s).await
                }
                Ok((code, v)) => {
                    println!("{}", v);
                    if code == 400 { 4 } else { 2 }
                }
                Err(e) => {
                    println!("{}", json!({"error": e, "phase": "submit"}));
                    2
                }
            }
        }
        Ctl::Status { id } => match call("GET", &format!("/api/task/{}", id), None).await {
            Ok((200, v)) => {
                println!("{}", v);
                0
            }
            Ok((404, v)) => {
                println!("{}", v);
                4
            }
            Ok((_, v)) => {
                println!("{}", v);
                2
            }
            Err(_) => {
                println!("{}", json!({"error": "daemon down"}));
                2
            }
        },
        Ctl::List => match call("GET", "/api/tasks", None).await {
            Ok((200, v)) => {
                println!("{}", v);
                0
            }
            _ => {
                println!("{}", json!({"error": "daemon down"}));
                2
            }
        },
        Ctl::Cancel { id } => match call("DELETE", &format!("/api/task/{}", id), None).await {
            Ok((200, v)) => {
                println!("{}", v);
                0
            }
            Ok((_, v)) => {
                println!("{}", v);
                4
            }
            Err(_) => {
                println!("{}", json!({"error": "daemon down"}));
                2
            }
        },
        Ctl::Wait { id, timeout_s } => {
            if let Err(e) = ensure_daemon() {
                return e;
            }
            wait_loop(&id, timeout_s).await
        }
        Ctl::Tail { id, since, follow } => tail_loop(&id, since, follow).await,
    }
}

/// 轮询到终态; 返回退出码(0=done 1=failed/cancelled/timeout 3=等待超时 2=daemon丢失 4=任务不存在)
async fn wait_loop(id: &str, timeout_s: u64) -> i32 {
    let deadline = now_ms() + timeout_s * 1000;
    let dir = crate::events::tasks_root().join(id);
    loop {
        if now_ms() > deadline {
            println!("{}", json!({"error": "wait timeout", "task_id": id, "state": "running-or-queued",
                "note": "wait gave up but the task is still alive; use ctl status to check"}));
            return 3;
        }
        match call("GET", &format!("/api/task/{}", id), None).await {
            Ok((200, v)) => {
                let st = v["state"].as_str().unwrap_or("running").to_string();
                if crate::events::is_terminal(&st) {
                    println!("{}", v);
                    return if st == "done" { 0 } else { 1 };
                }
                std::thread::sleep(Duration::from_millis(1000));
            }
            Ok((404, _)) => {
                // 目录不存在 = 这个 id 从未创建(提交回执返回前 status.json 已落盘, 无竞窗) → 立即 4
                if !dir.exists() {
                    println!("{}", json!({"error": "task not found", "task_id": id}));
                    return 4;
                }
                std::thread::sleep(Duration::from_millis(500)); // 排队中 status 尚未可读
            }
            Ok((_, v)) => {
                println!("{}", v);
                return 2;
            }
            Err(_) => {
                println!("{}", json!({"error": "daemon lost during wait", "task_id": id,
                    "note": "if the daemon was restarted, ctl status will show this task as failed(interrupted)"}));
                return 2;
            }
        }
    }
}

/// 轮询事件流: 打印 seq>=since 的新行; 终态后无新行即退出
async fn tail_loop(id: &str, mut since: u64, follow: bool) -> i32 {
    // 等任务目录出现(排队中可能还没 events)
    let root = dirs::home_dir().unwrap_or_default().join(".freehand/tasks").join(id);
    let waited = now_ms() + 15_000;
    while !root.exists() {
        if now_ms() > waited {
            println!("{}", json!({"error": "task dir not found", "task_id": id}));
            return 4;
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    loop {
        match call("GET", &format!("/api/events/{}?since={}", id, since), None).await {
            Ok((200, v)) => {
                let events_str = v["events"].as_str().unwrap_or("");
                for line in events_str.lines() {
                    if let Ok(ev) = serde_json::from_str::<Value>(line) {
                        since = since.max(ev["seq"].as_u64().unwrap_or(0) + 1);
                    }
                    println!("{}", line);
                }
                let st = v["state"].as_str().unwrap_or("running").to_string();
                let terminal = crate::events::is_terminal(&st);
                if terminal && events_str.is_empty() {
                    return if st == "done" { 0 } else { 1 };
                }
                if !follow && terminal {
                    return if st == "done" { 0 } else { 1 };
                }
                std::thread::sleep(Duration::from_millis(800));
            }
            Ok((404, _)) => {
                println!("{}", json!({"error": "task not found", "task_id": id}));
                return 4;
            }
            Ok((_, v)) => {
                println!("{}", v);
                return 2;
            }
            Err(_) => {
                println!("{}", json!({"error": "daemon lost during tail", "task_id": id}));
                return 2;
            }
        }
    }
}
