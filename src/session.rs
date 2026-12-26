// session.rs — 会话/上下文管理(v5.4): 自管上下文 + 规则压缩(A1 语义升级) + LLM 滚动摘要
use crate::config::{Config, Provider};
use anyhow::{Context as _, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

// ---------------- 近似 token 计量(chars/4, v1 简化, 误差±10%) ----------------
pub fn approx_tokens(s: &str) -> u64 {
    (s.chars().count() as u64).div_ceil(4)
}

pub struct Session {
    pub dir: PathBuf,
    pub items: Vec<Value>,
    pub turn: u64,
    pub in_tok: u64,
    pub cached_tok: u64,
    pub out_tok: u64,
    pub started: std::time::Instant,
    pub compactions: u64,             // A2: 压缩次数(规则压缩+LLM摘要)
    pub changed_files: Vec<String>,   // C3: 本会话改动/生成的文件(artifacts.json 持久化)
}

pub fn chrono_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    format!("{}", secs)
}

fn artifacts_path(dir: &Path) -> PathBuf {
    dir.join("artifacts.json")
}

impl Session {
    pub fn new(home: &Path, resume: bool) -> Result<Session> {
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
        Self::open(dir)
    }

    /// 按名字建/续会话(daemon 每任务一个: sess-<task_id>, 与任务目录一一对应)
    pub fn named(home: &Path, name: &str) -> Result<Session> {
        let sess_root = home.join(".freehand/sessions");
        std::fs::create_dir_all(&sess_root)?;
        let dir = sess_root.join(name);
        std::fs::create_dir_all(&dir)?;
        Self::open(dir)
    }

    fn open(dir: PathBuf) -> Result<Session> {
        let transcript = dir.join("transcript.json");
        let items = if transcript.exists() {
            let v: Value = serde_json::from_str(&std::fs::read_to_string(&transcript)?)?;
            v.get("items").and_then(|i| i.as_array()).cloned().unwrap_or_default()
        } else {
            Vec::new()
        };
        let changed_files: Vec<String> = std::fs::read_to_string(artifacts_path(&dir))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("files").and_then(|f| f.as_array()).cloned())
            .map(|arr| arr.into_iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        Ok(Session {
            dir,
            items,
            turn: 0,
            in_tok: 0,
            cached_tok: 0,
            out_tok: 0,
            started: std::time::Instant::now(),
            compactions: 0,
            changed_files,
        })
    }

    pub fn transcript_path(&self) -> PathBuf {
        self.dir.join("transcript.json")
    }

    pub fn save(&self) -> Result<()> {
        let path = self.transcript_path();
        let text = serde_json::to_string_pretty(&json!({ "items": self.items }))?;
        std::fs::write(&path, text)?;
        Ok(())
    }

    pub fn push(&mut self, item: Value) {
        self.items.push(item);
    }

    /// C3: 记录改动文件(去重 + 持久化 artifacts.json)
    pub fn record_change(&mut self, path: &str) {
        if !self.changed_files.iter().any(|x| x == path) {
            self.changed_files.push(path.to_string());
            let _ = std::fs::write(
                artifacts_path(&self.dir),
                serde_json::to_string_pretty(&json!({"files": self.changed_files})).unwrap_or_default(),
            );
        }
    }

    pub fn append_meter(&mut self, line: &str) {
        // 计量行作为轻量 user 消息进入上下文(与 Freehand 让模型看到计量行的效果一致)
        self.push(json!({
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": format!("[meter] {}", line)}]
        }));
    }

    pub fn ctx_tokens(&self) -> u64 {
        let s = serde_json::to_string(&self.items).unwrap_or_default();
        approx_tokens(&s)
    }
}

pub fn sess_tokens(sess: &Session) -> u64 {
    approx_tokens(&serde_json::to_string(&sess.items).unwrap_or_default())
}

// ---------------- 上下文压缩钩子(规则版, 与 llm-compactor TS 包同语义) ----------------
// 触发: 上下文 tokens ≥ 85% × min(各家 window) − 4K reserve
// 动作: 保护尾部; 老轮 tool 结果掐头(200)去尾(600), 中段省略; 错误行永不丢(尾部必含)
// A1 升级: 老轮 write_file/edit_file 的 arguments 里嵌的全文 → 内容替换为占位符(路径保留),
//          这是旧机制漏掉的最大膨胀源(一次写盘 = 内容存两份: arguments + output)
const COMPACT_HEAD_CHARS: usize = 200;
const COMPACT_TAIL_CHARS: usize = 600;
const COMPACT_RESERVE: u64 = 4096;

fn slim_call_arguments(it: &mut Value) -> bool {
    // 对 write_file/edit_file 的 arguments 瘦身: 大字符串字段替换为占位符, 保留 path
    let name = it["name"].as_str().unwrap_or("");
    if name != "write_file" && name != "edit_file" {
        return false;
    }
    let args: Value = match serde_json::from_str(it["arguments"].as_str().unwrap_or("{}")) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let mut slim = json!({});
    let mut slimmed = false;
    for (k, v) in args.as_object().map(|o| o.clone()).unwrap_or_default() {
        if let Some(s) = v.as_str() {
            if (k == "content" || k == "old" || k == "new") && s.len() > 200 {
                slim[&k] = json!(format!("[已省略 {} 字节 — 内容见同轮 write/edit 结果或磁盘]", s.len()));
                slimmed = true;
                continue;
            }
        }
        slim[&k] = v;
    }
    if slimmed {
        it["arguments"] = json!(slim.to_string());
    }
    slimmed
}

pub fn compact_context(sess: &mut Session, min_window: u64) {
    let budget = (min_window as f64 * 0.85) as i64 - COMPACT_RESERVE as i64;
    let now = approx_tokens(&serde_json::to_string(&sess.items).unwrap_or_default()) as i64;
    if now < budget {
        return; // 未到硬阈值
    }
    let n = sess.items.len();
    // 保护: 从尾部往前累计 ≤30% tokens 的原始内容(至少 4 条; 最多 24 条)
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
    // 尾部保护区内的"巨型已消费工具输出"(单条 ≥25% 总量)强制可压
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

    // A1: 先对老轮的 write_file/edit_file arguments 瘦身(内容占位, 路径保留)
    for i in 0..n {
        if compressible[i] && sess.items[i]["type"].as_str() == Some("function_call") {
            slim_call_arguments(&mut sess.items[i]);
        }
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
        sess.compactions += 1;
        sess.save().ok();
    }
}

// ---------------- LLM 滚动摘要(70% 软线; 按轮边界切, 不拆 tool 配对) ----------------
pub async fn summarize_old_turns(cfg: &Config, sess: &mut Session, min_window: u64) -> bool {
    let mut user_pos: Vec<usize> = Vec::new();
    for (i, it) in sess.items.iter().enumerate() {
        let c = it["content"].to_string();
        if it["type"].as_str() == Some("message")
            && it["role"].as_str() == Some("user")
            && !c.contains("[meter]")
            && !c.contains("[compactor")
            && !c.contains("[framework note]")
            && !c.contains("[skills]")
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
    let mut block = String::new();
    for it in &sess.items[..cut] {
        let s = serde_json::to_string(it).unwrap_or_default();
        block.push_str(&s);
        block.push('\n');
        if block.len() > 12_000 {
            break;
        }
    }
    let p: Provider = match cfg.providers.first() {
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
    // 国内端点走直连客户端(原一律走代理客户端: 系统代理断链时摘要静默失败)
    let client = crate::router::client_for(&p);
    let resp = match client
        .post(format!("{}/chat/completions", p.api_base))
        .bearer_auth(&p.api_key)
        .json(&body)
        .timeout(std::time::Duration::from_secs(p.llm_timeout_s.clamp(5, 180)))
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
    sess.compactions += 1;
    let after = sess_tokens(sess);
    eprintln!(
        "[compact-summary] LLM 滚动摘要: 裁掉前 {} 条 → 现上下文 {} tok (窗口 {})",
        cut, after, min_window
    );
    true
}
