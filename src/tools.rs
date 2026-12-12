// tools.rs — 工具集: bash / 文件三件套 / grep / subtask(v5.4)
// 哲学不变: 极简但够用; 新增文件工具绕开 shell 编码坑并省 token
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

// ---------------- 系统提示词(忠实复刻 Freehand prompt.md; v5.4 更新工具清单) ----------------
pub const PROMPT_TEMPLATE: &str = r#"You are a coding agent. You run inside a minimal framework: one loop that sends this conversation to you, executes the tools you call, and appends their results. Nothing else is decided for you. How you approach the task, how you use your context, and so on are all yours to manage. We do not restrict how you complete the task; your goal is to complete it as efficiently and accurately as possible, giving it your best effort.

Tools: shell (bash or PowerShell), read_file, write_file, edit_file (exact string replacement), grep (regex search). Top-level sessions also have subtask: independent sub-work runs in fresh sessions; multiple subtask calls in one turn execute in parallel.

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
    let child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let child = match child {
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
    let path = match args["path"].as_str() {
        Some(p) => p.to_string(),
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
        Err(e) => format!("read_file: {} ({})", e, path),
    }
}

/// 返回 (输出, 变更文件路径)
pub fn run_write_file(args: &Value) -> (String, Option<String>) {
    let path = match args["path"].as_str() {
        Some(p) => p.to_string(),
        None => return ("write_file: path is required".into(), None),
    };
    let content = args["content"].as_str().unwrap_or("");
    let pb = PathBuf::from(&path);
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
    let text = match std::fs::read_to_string(&path) {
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
    match std::fs::write(&path, &replaced) {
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
    let root_path = PathBuf::from(&root);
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
    let child = Command::new(exe)
        .arg("-p")
        .arg(&prompt)
        .env("FREEHAND_DEPTH", "1")     // 防套娃: 子会话无 subtask 工具
        .env("FREEHAND_NTFY", "0")      // 子会话完成不重复推送 ntfy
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

/// 供并行 spawn 使用('static)
pub async fn run_subtask(prompt: String) -> String {
    run_subtask_inner(prompt).await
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
