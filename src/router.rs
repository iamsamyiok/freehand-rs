// router.rs — 多供应商分流(v5.4): 优先级池 + 熔断/预算 + A3 成功率自学习重排序
// v0.6.5: 单次请求超时可配(原硬编码 600s); 失败/重试/切换全部进事件流(llm_try/llm_error/route_switch)
use crate::config::{ApiStyle, Config, Provider};
use crate::events;
use crate::session::Session;
use crate::tools::agent_tools;
use crate::tools::PROMPT_TEMPLATE;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;

// ---------------- HTTP 客户端复用(全局单例: 避免每轮 TLS 重新握手) ----------------
static HTTP_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
static HTTP_CLIENT_NOPROXY: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();

pub fn http() -> &'static reqwest::Client {
    HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5)) // DNS/TCP 卡死 5s 快速失败
            .build()
            .expect("reqwest client build")
    })
}

/// 国内端点专用: 绕系统代理直连(火山/魔搭等, no_proxy=true 的供应商走这里)
pub fn http_noproxy() -> &'static reqwest::Client {
    HTTP_CLIENT_NOPROXY.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .no_proxy()
            .build()
            .expect("reqwest noproxy client build")
    })
}

#[inline]
pub fn client_for(p: &Provider) -> &'static reqwest::Client {
    if p.no_proxy { http_noproxy() } else { http() }
}

// ---------------- 跨进程分流状态(~/.freehand/state.json) ----------------
#[derive(Default)]
pub struct RouterState {
    pub day: String,
    pub used: HashMap<String, u64>,
    pub cooldown_until: HashMap<String, u64>,
    pub stats: HashMap<String, [u64; 2]>, // A3: name → [成功, 失败]
}

pub fn state_path() -> Result<PathBuf> {
    let home = dirs::home_dir().context("无法确定 home 目录")?;
    Ok(home.join(".freehand/state.json"))
}

use std::path::PathBuf;

fn today_stamp() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    format!("{}", secs / 86400)
}

impl RouterState {
    pub fn load() -> RouterState {
        let mut st = RouterState {
            day: today_stamp(),
            used: HashMap::new(),
            cooldown_until: HashMap::new(),
            stats: HashMap::new(),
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
                // stats 跨天保留(样本累积)
                if let Some(m) = v["stats"].as_object() {
                    for (k, x) in m {
                        if let Some(arr) = x.as_array() {
                            if arr.len() == 2 {
                                st.stats.insert(k.clone(), [arr[0].as_u64().unwrap_or(0), arr[1].as_u64().unwrap_or(0)]);
                            }
                        }
                    }
                }
            }
        }
        st
    }

    pub fn save(&self) {
        let mut stats_obj = serde_json::Map::new();
        for (k, v) in &self.stats {
            stats_obj.insert(k.clone(), json!(v));
        }
        let v = json!({
            "day": self.day,
            "used": self.used,
            "cooldown_until": self.cooldown_until,
            "stats": stats_obj,
        });
        if let Ok(p) = state_path() {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&p, serde_json::to_string(&v).unwrap_or_default());
        }
    }

    pub fn available(&self, p: &Provider) -> bool {
        if let Some(&until) = self.cooldown_until.get(&p.name) {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
            if now < until {
                return false;
            }
        }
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
        let e = self.stats.entry(p.name.clone()).or_insert([0, 0]);
        e[0] += 1;
        self.save();
    }

    fn cool_down(&mut self, p: &Provider, secs: u64) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        self.cooldown_until.insert(p.name.clone(), now + secs);
        let e = self.stats.entry(p.name.clone()).or_insert([0, 0]);
        e[1] += 1;
        self.save();
    }

    pub fn used_of(&self, name: &str) -> u64 {
        self.used.get(name).copied().unwrap_or(0)
    }
}

// ---------------- 错误分类(决定重试/切换) ----------------
enum ErrClass {
    Retry,  // 429/5xx/网络: 同家退避重试
    Switch, // 配额/模型不可用: 冷却后切下一家
}

fn classify_status(status: u16, _body: &str) -> ErrClass {
    match status {
        429 => ErrClass::Retry,
        401 | 403 | 404 => ErrClass::Switch,
        402 => ErrClass::Switch,
        400 | 422 => ErrClass::Switch,
        500..=599 => ErrClass::Retry,
        _ => ErrClass::Retry,
    }
}

/// 从错误文本提取 HTTP 状态码("HTTP 429 from ..."); 无则 None(网络错误/超时/BODY-ERROR)
fn http_code(msg: &str) -> Option<u16> {
    msg.strip_prefix("HTTP ").and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next()).and_then(|s| s.parse::<u16>().ok())
}

fn cooldown_secs(status: u16) -> u64 {
    match status {
        429 => 600,
        402 => 3600,
        401 | 403 => 1800,
        404 => 3600,
        _ => 300,
    }
}

// ---------------- A3: 成功率自学习重排序 ----------------
// 规则: 强模型档(priority≥9)永远最后; 样本 ≥5 且成功率 <40% 的家降级到健康家之后
fn ordered_pool<'a>(providers: &'a [Provider], state: &RouterState) -> Vec<&'a Provider> {
    let mut v: Vec<&Provider> = providers.iter().collect();
    v.sort_by_key(|p| {
        let strong = p.priority >= 9;
        let sf = state.stats.get(&p.name).copied().unwrap_or([0, 0]);
        let (s, f) = (sf[0], sf[1]);
        let n = s + f;
        let unhealthy = n >= 5 && (s as f64 / n as f64) < 0.4;
        (strong as u8, unhealthy as u8, p.priority)
    });
    v
}

// ---------------- 系统提示词(忠实复刻 Freehand prompt.md; v5.4 更新工具清单) ----------------
// PROMPT_TEMPLATE 见 tools.rs

// ---------------- Usage ----------------
#[derive(Default, Clone, Copy)]
pub struct Usage {
    pub in_tok: u64,
    pub cached: u64,
    pub out_tok: u64,
}

async fn call_responses(p: &Provider, session: &Session) -> Result<(Vec<Value>, Usage)> {
    let body = json!({
        "model": p.model,
        "instructions": PROMPT_TEMPLATE.replace("{transcript_path}", &session.transcript_path().to_string_lossy())
                                       .replace("{image_part}", "an input_image part"),
        "input": session.items,
        "tools": agent_tools().await,
        "parallel_tool_calls": false,
        "reasoning": {"effort": p.reasoning_effort},
        "store": false,
        "stream": false,
    });
    let resp = client_for(p)
        .post(format!("{}/responses", p.api_base))
        .bearer_auth(&p.api_key)
        .json(&body)
        .timeout(std::time::Duration::from_secs(p.llm_timeout_s.max(5)))
        .send()
        .await
        .context("LLM 请求失败")?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        bail!("HTTP {} from {}: {}", status, p.api_base, text.chars().take(400).collect::<String>());
    }
    let v: Value = serde_json::from_str(&text).with_context(|| format!("响应非 JSON: {}", text.chars().take(200).collect::<String>()))?;
    if !v["error"].is_null() {
        bail!("BODY-ERROR 200 from {}: {}", p.api_base, v["error"].to_string().chars().take(300).collect::<String>());
    }
    let u = &v["usage"];
    let usage = Usage {
        in_tok: u["input_tokens"].as_u64().unwrap_or(0),
        cached: u["input_tokens_details"]["cached_tokens"].as_u64()
            .or_else(|| u["prompt_cache_hit_tokens"].as_u64())
            .unwrap_or(0),
        out_tok: u["output_tokens"].as_u64().unwrap_or(0),
    };
    let output = v["output"].as_array().cloned().unwrap_or_default();
    Ok((output, usage))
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
    let tools: Vec<Value> = agent_tools().await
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
    let resp = client_for(p)
        .post(format!("{}/chat/completions", p.api_base))
        .bearer_auth(&p.api_key)
        .json(&body)
        .timeout(std::time::Duration::from_secs(p.llm_timeout_s.max(5)))
        .send()
        .await
        .context("LLM 请求失败")?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        bail!("HTTP {} from {}: {}", status, p.api_base, text.chars().take(400).collect::<String>());
    }
    let v: Value = serde_json::from_str(&text).with_context(|| format!("响应非 JSON: {}", text.chars().take(200).collect::<String>()))?;
    if !v["error"].is_null() {
        bail!("BODY-ERROR 200 from {}: {}", p.api_base, v["error"].to_string().chars().take(300).collect::<String>());
    }
    let u = &v["usage"];
    let usage = Usage {
        in_tok: u["prompt_tokens"].as_u64().unwrap_or(0),
        cached: u["prompt_tokens_details"]["cached_tokens"].as_u64()
            .or_else(|| u["prompt_cache_hit_tokens"].as_u64())
            .unwrap_or(0),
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

// ---------------- 分流调用: 自学习排序池逐家尝试 + 类别感知重试 ----------------
// 每次尝试/失败/切换都落事件: 排队方看事件流即知"卡在哪家第几次", 不必靠猜
pub async fn call_model_routed(
    cfg: &Config,
    sess: &Session,
    state: &mut RouterState,
) -> Result<(Vec<Value>, Usage, String, u32)> {
    let pool = ordered_pool(&cfg.providers, state);
    let mut last_err = String::new();
    let mut attempts_total = 0u32;
    let mut last_failed: Option<String> = None;

    for (rank, p) in pool.iter().enumerate() {
        if !state.available(p) {
            eprintln!("[route] {} 跳过(冷却中或预算尽)", p.name);
            events::emit("route_skip", json!({"provider": p.name, "reason": "cooldown-or-budget"}));
            continue;
        }
        if let Some(from) = last_failed.take() {
            events::emit("route_switch", json!({"from": from, "to": p.name, "reason": last_err}));
        }
        // 同一家: 最多 3 次尝试(1 + 2 重试), 仅 Retry 类才重试
        for attempt in 0..3u32 {
            attempts_total += 1;
            events::emit("llm_try", json!({"provider": p.name, "attempt": attempt + 1, "rank": rank + 1, "timeout_s": p.llm_timeout_s}));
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
                    return Ok((items, usage, p.name.clone(), attempts_total));
                }
                Err(e) => {
                    let msg = events::redact(&format!("{}", e));
                    // BODY-ERROR 200(过载)/网络错误/超时 → 无状态码 → 可重试
                    let code = http_code(&msg);
                    let class = match code {
                        Some(c) => classify_status(c, &msg),
                        None => ErrClass::Retry,
                    };
                    last_err = msg.chars().take(160).collect();
                    match class {
                        ErrClass::Retry if attempt < 2 => {
                            let wait = 2u64.pow(attempt) * 1000; // 2s / 4s
                            eprintln!("[route] {} 第{}次失败, {}ms 后重试: {}", p.name, attempt + 1, wait, last_err);
                            events::emit("llm_error", json!({"provider": p.name, "attempt": attempt + 1, "class": "retry", "status": code, "delay_ms": wait, "error": last_err}));
                            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                        }
                        ErrClass::Retry => {
                            eprintln!("[route] {} 重试耗尽, 切下一家: {}", p.name, last_err);
                            state.cool_down(p, cooldown_secs(429));
                            events::emit("llm_error", json!({"provider": p.name, "attempt": attempt + 1, "class": "retry-exhausted", "status": code, "error": last_err}));
                            last_failed = Some(p.name.clone());
                            break;
                        }
                        ErrClass::Switch => {
                            eprintln!("[route] {} 不可重试错误, 冷却后切换: {}", p.name, last_err);
                            state.cool_down(p, cooldown_secs(code.unwrap_or(0)));
                            events::emit("llm_error", json!({"provider": p.name, "attempt": attempt + 1, "class": "switch", "status": code, "error": last_err}));
                            last_failed = Some(p.name.clone());
                            break;
                        }
                    }
                }
            }
        }
    }
    bail!("所有 LLM 供应商均不可用; 最后错误: {}", last_err)
}
