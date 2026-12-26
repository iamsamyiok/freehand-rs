// tools.rs — 工具集: bash / 文件三件套 / grep / subtask(v5.4)
// 哲学不变: 极简但够用; 新增文件工具绕开 shell 编码坑并省 token
use serde_json::{json, Value};
use std::path::Path;

// ---------------- 系统提示词(忠实复刻 Freehand prompt.md; v5.4 更新工具清单) ----------------
pub const PROMPT_TEMPLATE: &str = r#"You are a coding agent. You run inside a minimal framework: one loop that sends this conversation to you, executes the tools you call, and appends their results. Nothing else is decided for you. How you approach the task, how you use your context, and so on are all yours to manage. We do not restrict how you complete the task; your goal is to complete it as efficiently and accurately as possible, giving it your best effort.

Tools: shell (bash or PowerShell), read_file, write_file, edit_file (exact string replacement), grep (regex search), web_search (live web search: current events, documentation, fact-checking — anything beyond local files; cite the URL when relying on a result). Top-level sessions also have subtask: independent sub-work runs in fresh sessions; multiple subtask calls in one turn execute in parallel.

Prefer read_file/write_file/edit_file over shell text utilities: they are safer (no escaping pitfalls), cheaper in tokens, and track changed files for the final artifact report.

Your editable context is stored in {transcript_path}. The framework writes it after every turn. You can edit it to remove, shorten or reorganize anything; if the file changes, your version is what gets sent next. Good context management should reduce overhead and remove irrelevant information from the context so you can stay more focused and do better work. To view an image, add it as {image_part} to {transcript_path}; you will see it on the next turn.

After each turn the framework appends one line with the turn number, the current context size, tokens and cost so far, and elapsed time. When the task is done, reply without calling a tool: that reply ends the task, so say what was produced and where."#;

// ---------------- bash 路径自动检测 ----------------
pub fn detect_bash_explicit() -> Option<String> {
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

pub fn resolve_bash(bash_path: &Option<String>) -> String {
    if let Some(p) = bash_path {
        return p.clone();
    }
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

// ---------------- shell 自动降级(bash 无 → PowerShell, Windows 双击即用) ----------------
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ShellKind {
    Bash,
    PowerShell,
}

static SHELL_KIND: std::sync::OnceLock<ShellKind> = std::sync::OnceLock::new();

pub fn shell_kind() -> ShellKind {
    *SHELL_KIND.get_or_init(|| {
        if let Ok(s) = std::env::var("FREEHAND_SHELL") {
            if s.eq_ignore_ascii_case("powershell") {
                return ShellKind::PowerShell;
            }
            if s.eq_ignore_ascii_case("bash") {
                return ShellKind::Bash;
            }
        }
        let probe = resolve_bash(&None);
        if probe != "bash" {
            return ShellKind::Bash;
        }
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
            return ShellKind::PowerShell;
        }
        #[cfg(not(windows))]
        {
            ShellKind::Bash
        }
    })
}

fn shell_tool_spec(kind: ShellKind) -> Value {
    let desc = match kind {
        ShellKind::Bash => "Run a shell command (bash -lc). Returns combined stdout+stderr and the exit code; killed after timeout_s seconds. Output is truncated at 8 KB, so redirect big output to a file and read the part you need. You can use curl for network requests (e.g. fetch weather/API data) — prefer `curl -sS` so progress bars don't eat the output budget. For long jobs: nohup CMD > LOG 2>&1 & then read LOG later.".to_string(),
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

// ---------------- 子进程登记(关停/取消时杀整棵进程树) ----------------
static SHELL_PID: std::sync::Mutex<Option<u32>> = std::sync::Mutex::new(None);
static SUBTASK_PIDS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

pub fn running_shell_pid() -> Option<u32> {
    *SHELL_PID.lock().unwrap()
}

/// shell 子进程 pid 登记: 离开作用域(正常返回/被取消丢弃)自动注销, 不留陈旧 pid
struct ShellPidGuard;
impl ShellPidGuard {
    fn set(pid: u32) -> ShellPidGuard {
        *SHELL_PID.lock().unwrap() = Some(pid);
        ShellPidGuard
    }
}
impl Drop for ShellPidGuard {
    fn drop(&mut self) {
        *SHELL_PID.lock().unwrap() = None;
    }
}

struct SubtaskPidGuard(u32);
impl SubtaskPidGuard {
    fn set(pid: u32) -> SubtaskPidGuard {
        SUBTASK_PIDS.lock().unwrap().push(pid);
        SubtaskPidGuard(pid)
    }
}
impl Drop for SubtaskPidGuard {
    fn drop(&mut self) {
        SUBTASK_PIDS.lock().unwrap().retain(|p| *p != self.0);
    }
}

/// 杀整棵进程树: Windows=taskkill /T; Unix=进程组(spawn 时 process_group(0))
/// 必须在父进程还活着时调用 —— 父进程先死, /T 就找不到它的子孙了
pub fn kill_tree(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .creation_flags(0x08000000)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", pid)])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

/// 杀掉所有在跑的 subtask 进程树(停止信号触发时由 run_loop 调用)
pub fn kill_all_subtasks() -> usize {
    let pids = SUBTASK_PIDS.lock().unwrap().clone();
    pids.iter().filter(|p| kill_tree(**p)).count()
}

/// daemon 关停: 杀在跑的 shell / subtask 进程树, 返回杀掉的树数
pub fn shutdown_kill_all() -> usize {
    let mut n = 0;
    if let Some(pid) = running_shell_pid() {
        if kill_tree(pid) {
            n += 1;
        }
    }
    n + kill_all_subtasks()
}

async fn read_pipe<R: tokio::io::AsyncRead + Unpin>(mut pipe: Option<R>) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    if let Some(p) = pipe.as_mut() {
        let _ = p.read_to_end(&mut buf).await;
    }
    buf
}

/// 收集 stdout/stderr 读取任务的结果(10s 上限: 后台子进程攥着管道不放也不至于挂死)
async fn drain(t_out: tokio::task::JoinHandle<Vec<u8>>, t_err: tokio::task::JoinHandle<Vec<u8>>) -> String {
    let (o, e) = tokio::time::timeout(std::time::Duration::from_secs(10), async { tokio::join!(t_out, t_err) })
        .await
        .unwrap_or_else(|_| (Ok(Vec::new()), Ok(Vec::new())));
    let bytes = |r: Result<Vec<u8>, tokio::task::JoinError>| r.unwrap_or_default();
    let mut s = String::from_utf8_lossy(&bytes(o)).into_owned();
    s.push_str(&String::from_utf8_lossy(&bytes(e)));
    s
}

fn format_exit(text: String, code: i32) -> String {
    if text.trim().is_empty() {
        format!("[exit code: {}]", code)
    } else {
        format!("{}\n[exit code: {}]", text.trim_end(), code)
    }
}

async fn run_shell_inner(kind: ShellKind, program: &str, command: &str, timeout_s: u64) -> String {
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
    // 任务上下文有工作目录就在那里跑(daemon 每任务独立目录)
    if let Some(wd) = crate::events::task_workdir() {
        cmd.current_dir(wd);
    }
    #[cfg(unix)]
    cmd.process_group(0); // 独立进程组: 超时/取消按组杀, 不留孤儿
    let child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return format!("shell: spawn failed: {}", e),
    };
    let pid = child.id().unwrap_or(0); // tokio: 已退出时为 None
    let _guard = ShellPidGuard::set(pid);
    // 管道边跑边读: 子进程刷爆管道缓冲也不会卡住 wait
    let t_out = tokio::spawn(read_pipe(child.stdout.take()));
    let t_err = tokio::spawn(read_pipe(child.stderr.take()));
    let res = tokio::select! {
        r = tokio::time::timeout(std::time::Duration::from_secs(timeout_s.max(1)), child.wait()) => r,
        s = crate::events::stop_signal() => {
            // 取消/预算到期: 在 future 内部杀整棵树(外层 select 只能杀直接子进程)
            kill_tree(pid);
            let _ = child.kill().await;
            let text = clean_progress(&drain(t_out, t_err).await);
            return format!(
                "{}[shell: {} — the process tree was killed; partial output above may be cut off]",
                truncate_output(text.trim_end()), s.label().to_uppercase()
            );
        }
    };
    let out = match res {
        Err(_) => {
            // 超时: 先杀整棵树(父还活着时 taskkill /T 才找得到子孙)再收尾; 已产出的部分输出保留
            kill_tree(pid);
            let _ = child.kill().await;
            let text = clean_progress(&drain(t_out, t_err).await);
            format!(
                "{}[shell: TIMEOUT after {}s — the process tree was killed; partial output above may be cut off. For a long job, start it detached and log to a file, then read the log later.]",
                truncate_output(text.trim_end()), timeout_s
            )
        }
        Ok(Err(e)) => format!("shell: wait failed: {}", e),
        Ok(Ok(status)) => {
            let text = clean_progress(&drain(t_out, t_err).await);
            format_exit(text, status.code().unwrap_or(-1))
        }
    };
    out
}

/// 统一入口(main.rs 调用): shell_kind 由参数传入避免重复探测
pub async fn run_shell(kind: ShellKind, program: &str, command: &str, timeout_s: u64) -> String {
    run_shell_inner(kind, program, command, timeout_s).await
}

/// 兼容旧调用(doctor 等): 只需 bash 时用
pub async fn run_bash(bash: &str, command: &str, timeout_s: u64) -> String {
    use tokio::process::Command;
    let child = Command::new(bash)
        .arg("-lc")
        .arg(command)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let child = match child {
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

// ---------------- 工具输出截断(8KB 上限, 头 6K + 尾 1.5K) ----------------
const OUT_CAP: usize = 8192;
const OUT_HEAD: usize = 6144;
const OUT_TAIL: usize = 1536;

fn floor_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) { i -= 1; }
    i
}

pub fn truncate_output(s: &str) -> String {
    if s.len() <= OUT_CAP {
        return s.to_string();
    }
    let h = floor_boundary(s, OUT_HEAD);
    let t = floor_boundary(s, s.len().saturating_sub(OUT_TAIL));
    if t <= h {
        return s.chars().take(OUT_CAP / 2).collect();
    }
    let omitted = t - h;
    format!("{}\n\n[... 输出过长: 省略中间 {} 字节, 保留头部与尾部 ...]\n\n{}", &s[..h], omitted, &s[t..])
}

// ---------------- 进度条刷屏清洗(v0.6.5) ----------------
// \r 覆盖式进度只留最终态; curl/wget 进度行与 ANSI 控制序列剔除 —— 对模型上下文只有噪声价值
fn ansi_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    // CSI 序列 + OSC 序列
    RE.get_or_init(|| regex::Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").unwrap())
}

fn is_progress_noise(line: &str) -> bool {
    let t = line.trim_start();
    t.contains("--:--:--")
        || t.starts_with("% Total")
        || t.starts_with("Dload")
        || t.starts_with("% Received")
        || (t.contains('%') && (t.contains("--.-") || t.ends_with("/s")))
}

/// 无 \r 且无 ANSI 时原样返回(零开销); 否则逐行取 \r 之后的最终片段并剔除进度行
pub fn clean_progress(s: &str) -> String {
    if !s.contains('\r') && !s.contains('\x1b') {
        return s.to_string();
    }
    let stripped = ansi_re().replace_all(s, "");
    let mut out = String::with_capacity(s.len());
    for (i, line) in stripped.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        // 行尾的 \r 是 CRLF 换行(内容在它前面), 不是进度覆盖符 —— 先剥掉再找覆盖符
        let core = line.strip_suffix('\r').unwrap_or(line);
        let seg = match core.rfind('\r') {
            Some(p) => &core[p + 1..],
            None => core,
        };
        if !is_progress_noise(seg) {
            out.push_str(seg);
        }
    }
    // 噪声行剔除后留下的连续空行压成一个
    while out.contains("\n\n\n") {
        out = out.replace("\n\n\n", "\n\n");
    }
    out
}

// ---------------- v5.4: read_file / write_file / edit_file / grep ----------------
fn read_file_spec() -> Value {
    json!({
        "type": "function",
        "name": "read_file",
        "description": "Read a text file with line numbers (cat -n style). Returns up to `limit` lines starting at 1-based `offset`. Cheaper and cleaner than dumping files via shell.",
        "parameters": {
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "offset": {"type": "integer", "description": "1-based start line (default 1)"},
                "limit": {"type": "integer", "description": "max lines to return (default 400)"}
            },
            "required": ["path"],
            "additionalProperties": false
        }
    })
}

fn write_file_spec() -> Value {
    json!({
        "type": "function",
        "name": "write_file",
        "description": "Create or overwrite a text file (UTF-8). Parent directories are created automatically. Prefer this over shell echo/heredoc: no escaping pitfalls.",
        "parameters": {
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "content": {"type": "string"}
            },
            "required": ["path", "content"],
            "additionalProperties": false
        }
    })
}

fn edit_file_spec() -> Value {
    json!({
        "type": "function",
        "name": "edit_file",
        "description": "Exact string replacement in a text file. `old` must appear exactly once unless replace_all=true; on failure nothing is modified. Always preferred over sed for surgical edits.",
        "parameters": {
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "old": {"type": "string"},
                "new": {"type": "string"},
                "replace_all": {"type": "boolean", "description": "replace every occurrence (default false)"}
            },
            "required": ["path", "old", "new"],
            "additionalProperties": false
        }
    })
}

fn grep_spec() -> Value {
    json!({
        "type": "function",
        "name": "grep",
        "description": "Regex search across text files under a directory. Returns up to max_results lines as 'path:line:text'. Skips .git/node_modules/target and binary-ish files. Use this to locate code instead of reading whole files.",
        "parameters": {
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "regular expression"},
                "path": {"type": "string", "description": "directory or file to search (default '.')"},
                "max_results": {"type": "integer", "description": "max matching lines (default 50)"},
                "ignore_case": {"type": "boolean", "description": "case-insensitive (default false)"}
            },
            "required": ["pattern"],
            "additionalProperties": false
        }
    })
}

pub fn run_read_file(args: &Value) -> String {
    // 相对路径在任务上下文内按任务工作目录解析(无上下文 = 进程 cwd, 与直接运行一致)
    let path = match args["path"].as_str() {
        Some(p) => crate::events::resolve_path(p),
        None => return "read_file: path is required".into(),
    };
    let offset = args["offset"].as_u64().unwrap_or(1).max(1) as usize;
    let limit = args["limit"].as_u64().unwrap_or(400).max(1) as usize;
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let lines: Vec<&str> = text.lines().collect();
            let total = lines.len();
            let start = offset - 1;
            if start >= total {
                return format!("read_file: offset {} 超出总行数 {} (共 {} 行)", offset, total, total);
            }
            let end = (start + limit).min(total);
            let mut out = String::new();
            for (i, l) in lines[start..end].iter().enumerate() {
                out.push_str(&format!("{:>5} | {}\n", start + i + 1, l));
            }
            out.push_str(&format!("[共 {} 行, 显示 {}-{}]", total, start + 1, end));
            out
        }
        Err(e) => format!("read_file: {} ({})", e, path.display()),
    }
}

/// 返回 (输出, 变更文件路径)
pub fn run_write_file(args: &Value) -> (String, Option<String>) {
    let path = match args["path"].as_str() {
        Some(p) => p.to_string(),
        None => return ("write_file: path is required".into(), None),
    };
    let content = args["content"].as_str().unwrap_or("");
    let pb = crate::events::resolve_path(&path);
    if let Some(dir) = pb.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            return (format!("write_file: 创建目录失败: {}", e), None);
        }
    }
    match std::fs::write(&pb, content) {
        Ok(_) => (format!("wrote {} bytes → {}", content.len(), path), Some(path)),
        Err(e) => (format!("write_file: {} ({})", e, path), None),
    }
}

/// 返回 (输出, 变更文件路径)
pub fn run_edit_file(args: &Value) -> (String, Option<String>) {
    let path = match args["path"].as_str() {
        Some(p) => p.to_string(),
        None => return ("edit_file: path is required".into(), None),
    };
    let old = args["old"].as_str().unwrap_or("");
    let new = args["new"].as_str().unwrap_or("");
    let replace_all = args["replace_all"].as_bool().unwrap_or(false);
    if old.is_empty() {
        return ("edit_file: old is required and must not be empty".into(), None);
    }
    let pb = crate::events::resolve_path(&path);
    let text = match std::fs::read_to_string(&pb) {
        Ok(t) => t,
        Err(e) => return (format!("edit_file: {} ({})", e, path), None),
    };
    let count = text.matches(old).count();
    if count == 0 {
        return (format!("edit_file: old 未找到(0 处) — 文件未被修改。请先 read_file 确认精确内容 (含缩进/换行), path={}", path), None);
    }
    if count > 1 && !replace_all {
        return (format!("edit_file: old 出现 {} 处(非唯一) — 文件未被修改。请扩大上下文使 old 唯一, 或 replace_all=true", count), None);
    }
    let replaced = if replace_all { text.replace(old, new) } else { text.replacen(old, new, 1) };
    match std::fs::write(&pb, &replaced) {
        Ok(_) => (format!("edited {} → 替换 {} 处", path, if replace_all { count } else { 1 }), Some(path)),
        Err(e) => (format!("edit_file: 写回失败: {}", e), None),
    }
}

pub fn run_grep(args: &Value) -> String {
    let pattern = match args["pattern"].as_str() {
        Some(p) => p.to_string(),
        None => return "grep: pattern is required".into(),
    };
    let root = args["path"].as_str().unwrap_or(".").to_string();
    let max_results = args["max_results"].as_u64().unwrap_or(50).max(1) as usize;
    let ignore_case = args["ignore_case"].as_bool().unwrap_or(false);
    let re = match regex::RegexBuilder::new(&pattern)
        .case_insensitive(ignore_case)
        .build()
    {
        Ok(r) => r,
        Err(e) => return format!("grep: 正则无效: {} (pattern={})", e, pattern),
    };
    let skip_dirs = [".git", "node_modules", "target", "__pycache__", "dist", ".venv", "venv"];
    let mut hits: Vec<String> = Vec::new();
    let mut scanned = 0usize;
    fn walk(
        dir: &Path,
        re: &regex::Regex,
        hits: &mut Vec<String>,
        scanned: &mut usize,
        max: usize,
        skip: &[&str],
        depth: usize,
    ) {
        if hits.len() >= max || depth > 8 {
            return;
        }
        let rd = match std::fs::read_dir(dir) {
            Ok(r) => r,
            Err(_) => return,
        };
        for e in rd.flatten() {
            if hits.len() >= max { return; }
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if p.is_dir() {
                if skip.contains(&name.as_str()) { continue; }
                walk(&p, re, hits, scanned, max, skip, depth + 1);
            } else {
                let md = match e.metadata() { Ok(m) => m, Err(_) => continue };
                if md.len() > 2_000_000 { continue; } // 跳过 >2MB(疑似二进制)
                let text = match std::fs::read_to_string(&p) { Ok(t) => t, Err(_) => continue };
                *scanned += 1;
                for (i, line) in text.lines().enumerate() {
                    if re.is_match(line) {
                        hits.push(format!("{}:{}:{}", p.display(), i + 1, line.trim()));
                        if hits.len() >= max { break; }
                    }
                }
            }
        }
    }
    let root_path = crate::events::resolve_path(&root);
    // 相对根目录: 输出里的路径还原成相对写法(省 token, 与无上下文时一致)
    let strip = if Path::new(&root).is_absolute() { None } else { crate::events::task_workdir() };
    if root_path.is_file() {
        if let Ok(text) = std::fs::read_to_string(&root_path) {
            for (i, line) in text.lines().enumerate() {
                if re.is_match(line) {
                    hits.push(format!("{}:{}:{}", root, i + 1, line.trim()));
                    if hits.len() >= max_results { break; }
                }
            }
        }
    } else {
        walk(&root_path, &re, &mut hits, &mut scanned, max_results, &skip_dirs, 0);
    }
    if let Some(w) = &strip {
        let prefix = format!("{}", w.display());
        for h in &mut hits {
            *h = h.replacen(&prefix, ".", 1);
        }
    }
    let mut out = format!("[grep] {} 处命中 (扫描 {} 个文件, 上限 {})", hits.len(), scanned, max_results);
    if hits.is_empty() {
        out.push_str(" — 无匹配");
    }
    for h in &hits {
        out.push('\n');
        out.push_str(h);
    }
    out
}

// ---------------- subtask 子会话工具 ----------------
fn subtask_tool_spec() -> Value {
    json!({
        "type": "function",
        "name": "subtask",
        "description": "Run a sub-task in a fresh agent session (it has bash and file tools but no subtask of its own). Multiple subtask calls in one turn run IN PARALLEL — use this to decompose independent sub-work and get finished reports back. Provide fully self-contained prompts: sub-agents know nothing about this conversation.",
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

async fn run_subtask_inner(prompt: String) -> String {
    use tokio::process::Command;
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return format!("subtask: cannot locate current exe: {}", e),
    };
    let mut command = Command::new(exe);
    command
        .arg("-p")
        .arg(&prompt)
        .env("FREEHAND_DEPTH", "1")     // 防套娃: 子会话无 subtask 工具
        .env("FREEHAND_NTFY", "0");     // 子会话完成不重复推送 ntfy
    if let Some(wd) = crate::events::task_workdir() {
        command.current_dir(wd); // 子会话与父任务同一工作目录
    }
    #[cfg(unix)]
    command.process_group(0);
    let child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return format!("subtask: spawn failed: {}", e),
    };
    let pid = child.id().unwrap_or(0);
    let _guard = SubtaskPidGuard::set(pid);
    let t_out = tokio::spawn(read_pipe(child.stdout.take()));
    let t_err = tokio::spawn(read_pipe(child.stderr.take()));
    let res = tokio::select! {
        r = tokio::time::timeout(std::time::Duration::from_secs(900), child.wait()) => r,
        s = crate::events::stop_signal() => {
            // 取消/预算到期: 在 future 内部杀整棵子会话进程树
            kill_tree(pid);
            let _ = child.kill().await;
            let _ = drain(t_out, t_err).await;
            return format!("subtask: {} — killed by stop signal", s.label().to_uppercase());
        }
    };
    let (text, status) = match res {
        Err(_) => {
            kill_tree(pid);
            let _ = child.kill().await;
            let _ = drain(t_out, t_err).await;
            return "subtask: TIMEOUT after 900s — the process tree was killed".into();
        }
        Ok(Err(e)) => return format!("subtask: failed: {}", e),
        Ok(Ok(status)) => (drain(t_out, t_err).await, status),
    };
    let t = text.trim();
    let code = status.code().unwrap_or(-1);
    let body = if t.chars().count() > 8000 {
        let head: String = t.chars().take(4000).collect();
        let tail: String = t.chars().skip(t.chars().count() - 3800).collect();
        format!("{} […省略…]\n{}", head, tail)
    } else if t.is_empty() {
        "[subtask returned empty]".into()
    } else {
        t.to_string()
    };
    if code == 0 { body } else { format!("[subtask exit code: {}]\n{}", code, body) }
}

/// 供并行 spawn 使用('static)
pub async fn run_subtask(prompt: String) -> String {
    run_subtask_inner(prompt).await
}

// ---------------- web_search: Keenable 免费公共搜索端点(无 key, v5.8) ----------------
const KEENABLE_URL: &str = "https://api.keenable.ai/v1/search/public";

fn web_search_spec() -> Value {
    json!({
        "type": "function",
        "name": "web_search",
        "description": "Web search via Keenable keyless public endpoint. Returns ranked results with title, URL and snippet. Use it whenever the answer depends on current web information: news, releases, docs, research, fact-checking. Snippets are starting points — fetch the page (e.g. via shell curl) before relying on a claim.",
        "parameters": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Natural-language query; describe the ideal page, not bare keywords"},
                "site": {"type": "string", "description": "Restrict to one domain, e.g. 'arxiv.org'"},
                "exclude_domains": {"type": "array", "items": {"type": "string"}, "description": "Hosts to exclude (each covers its subdomains), e.g. ['pinterest.com', 'quora.com']"},
                "published_after": {"type": "string", "description": "YYYY-MM-DD lower bound on publish date"},
                "published_before": {"type": "string", "description": "YYYY-MM-DD upper bound on publish date"},
                "objective": {"type": "string", "description": "2-3 plain sentences on what the search is for; improves ranking. Max 1000 chars; no confidential details"}
            },
            "required": ["query"]
        }
    })
}

pub async fn run_web_search(args: &Value) -> String {
    let Some(query) = args["query"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return "web_search: query is required".into();
    };
    let mut payload = json!({"query": query, "mode": "pro"});
    for k in ["site", "published_after", "published_before", "objective"] {
        if let Some(s) = args[k].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            payload[k] = json!(s);
        }
    }
    if let Some(domains) = args["exclude_domains"].as_array() {
        let list: Vec<&str> = domains.iter().filter_map(|d| d.as_str()).map(str::trim).filter(|s| !s.is_empty()).collect();
        if !list.is_empty() {
            payload["exclude_domains"] = json!(list);
        }
    }
    let resp = match crate::router::http()
        .post(KEENABLE_URL)
        .header("X-Keenable-Title", "freehand-rs")
        .json(&payload)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return format!("web_search: 请求失败 — {} (检查网络/代理后重试, 或改用本地资料)", e),
    };
    let status = resp.status().as_u16();
    if status == 429 {
        return "web_search: 公共端点限流(429) — 稍等重试; 不急可换措辞再搜".into();
    }
    let text = match resp.text().await {
        Ok(t) => t,
        Err(e) => return format!("web_search: 读取响应失败 — {}", e),
    };
    if status != 200 {
        return format!("web_search: HTTP {} — {}", status, text.chars().take(300).collect::<String>());
    }
    let v: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return format!("web_search: 响应非 JSON — {}", text.chars().take(200).collect::<String>()),
    };
    let mut out = Vec::new();
    if let Some(w) = v["warning"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        out.push(format!("Note: {}", w));
    }
    let results = v["results"].as_array().cloned().unwrap_or_default();
    if results.is_empty() {
        out.push("No results.".into());
        return out.join("\n");
    }
    for (i, r) in results.iter().enumerate() {
        let title = r["title"].as_str().unwrap_or("Untitled");
        let url = r["url"].as_str().unwrap_or("");
        let snippet = r["snippet"].as_str().or_else(|| r["description"].as_str()).unwrap_or("")
            .replace('\n', " ")
            .trim()
            .to_string();
        let snippet = if snippet.chars().count() > 400 {
            format!("{}...", snippet.chars().take(400).collect::<String>())
        } else {
            snippet
        };
        out.push(format!("{}. {}\n   {}", i + 1, title, url));
        if !snippet.is_empty() {
            out.push(format!("   {}", snippet));
        }
    }
    out.join("\n")
}

// ---------------- 工具清单 ----------------
pub async fn agent_tools() -> Vec<Value> {
    // FREEHAND_DEPTH=1(子会话)时不含 subtask, 防无限套娃
    let depth: u32 = std::env::var("FREEHAND_DEPTH").unwrap_or_default().parse().unwrap_or(0);
    let mut v = vec![
        shell_tool_spec(shell_kind()),
        read_file_spec(),
        write_file_spec(),
        edit_file_spec(),
        grep_spec(),
        web_search_spec(),
    ];
    if depth == 0 {
        v.push(subtask_tool_spec());
    }
    // C6: MCP 工具(配置驱动, 默认空)
    v.extend(crate::mcp::tool_specs().await);
    v
}

// ---------------- B4: 危险命令识别(审批门禁) ----------------
const DANGER_RULES: &[(&str, &str)] = &[
    ("rm -rf", "递归强制删除"),
    ("rm -fr", "递归强制删除"),
    ("git push", "git 推送(外发动作)"),
    ("mkfs", "格式化文件系统"),
    ("dd if=", "磁盘直写"),
    ("format c:", "格式化系统盘"),
    ("remove-item -recurse", "PowerShell 递归删除"),
    ("rmdir /s", "递归删除目录"),
    ("del /f /s /q", "强制删除文件"),
    ("shutdown", "关机/重启"),
    ("reg add", "写注册表"),
    ("reg delete", "删注册表"),
    (":(){ :|:& };:", "fork 炸弹"),
    ("npm publish", "外发发布"),
    ("--force", "强推类参数"),
];

pub fn is_dangerous(cmd: &str) -> Option<String> {
    let low = cmd.to_lowercase();
    for (pat, why) in DANGER_RULES {
        if low.contains(pat) {
            return Some((*why).to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_progress_plain_text_untouched() {
        let s = "line1\nline2 中文 ✓\n";
        assert_eq!(clean_progress(s), s.to_string());
    }

    #[test]
    fn clean_progress_collapses_carriage_returns() {
        assert_eq!(clean_progress("Downloading 10%\rDownloading 50%\rDownloading 100%\nDone\n"), "Downloading 100%\nDone\n");
    }

    #[test]
    fn clean_progress_strips_curl_bars_and_ansi() {
        let raw = "  % Total    % Received % Xferd  Average Speed   Time    Time     Time  Current\r\n                                 Dload  Upload   Total   Spent    Left  Speed\r\n100   269  100   269    0     0   1234      0 --:--:-- --:--:-- --:--:--  1234\r\r\n{\"ok\":true}\n";
        let out = clean_progress(raw);
        assert!(out.contains("{\"ok\":true}"), "{}", out);
        assert!(!out.contains("--:--:--") && !out.contains("Dload") && !out.contains("% Total"));
        assert_eq!(clean_progress("\x1b[32mOK\x1b[0m\x1b[2K\n"), "OK\n");
        // wget 风格
        assert_eq!(clean_progress("47%[=====>          ]  1.20M  --.-K/s\r\nsaved\n"), "\nsaved\n");
    }

    #[test]
    fn clean_progress_crlf_becomes_lf() {
        assert_eq!(clean_progress("a\r\nb\r\n"), "a\nb\n");
    }

    #[test]
    fn exit_format() {
        assert_eq!(format_exit(String::new(), 3), "[exit code: 3]");
        assert_eq!(format_exit("hi\n".to_string(), 0), "hi\n[exit code: 0]");
    }

    #[cfg(windows)]
    #[test]
    fn kill_tree_tolerates_dead_pid() {
        // 不存在的 pid: 返回 false, 不 panic
        assert!(!kill_tree(4_000_000));
    }
}
