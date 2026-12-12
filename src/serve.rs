// serve.rs — C7 本地状态面板(v5.5): 只读 HTTP 看板, 手写 GET 服务器零依赖
// 路由: / (HTML) / /api/state (供应商健康) / /api/telemetry (聚合+最近)
use crate::config::{config_exists, load_config, default_config, Config};
use crate::router::state_path;
use anyhow::Result;
use serde_json::{json, Value};
use std::io::{Read, Write};

pub async fn serve(port: u16) -> Result<()> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", port))?;
    println!("[serve] 状态面板: http://127.0.0.1:{}  (Ctrl+C 退出)", port);
    // 配置一次性读入(供 /api/state)
    let cfg: Config = if config_exists() {
        load_config().unwrap_or_else(|_| default_config())
    } else {
        default_config()
    };
    let cfg_json = json!({
        "providers": cfg.providers.iter().map(|p| json!({
            "name": p.name, "model": p.model, "priority": p.priority,
            "daily_budget": p.daily_budget,
        })).collect::<Vec<_>>(),
        "max_turns": cfg.max_turns,
        "timeout_s": cfg.timeout_s,
        "hooks": {"on_turn_end": cfg.hooks.on_turn_end, "on_task_done": cfg.hooks.on_task_done},
    });
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut s = match stream { Ok(s) => s, Err(_) => continue };
            handle_conn(&mut s, &cfg_json);
        }
    });
    // 主线程挂起等 Ctrl+C
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
    }
}

fn handle_conn(s: &mut std::net::TcpStream, cfg_json: &Value) {
    let mut buf = [0u8; 2048];
    let n = match s.read(&mut buf) { Ok(n) => n, Err(_) => return };
    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
    let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
    let (code, ctype, body) = match path.as_str() {
        "/api/state" => ("200", "application/json", state_api(cfg_json)),
        "/api/telemetry" => ("200", "application/json", telemetry_api()),
        "/" | "" => ("200", "text/html; charset=utf-8", html_page()),
        _ => ("404", "text/plain; charset=utf-8", "not found".to_string()),
    };
    let resp = format!(
        "HTTP/1.1 {} OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n{}",
        code, ctype, body.len(), body
    );
    let _ = s.write_all(resp.as_bytes());
    let _ = s.flush();
}

fn state_api(cfg_json: &Value) -> String {
    let mut providers = Vec::new();
    if let Ok(txt) = std::fs::read_to_string(state_path().unwrap_or_default()) {
        if let Ok(st) = serde_json::from_str::<Value>(&txt) {
            if let Some(arr) = cfg_json["providers"].as_array() {
                for p in arr {
                    let name = p["name"].as_str().unwrap_or("");
                    let (s, f) = match st["stats"].get(name).and_then(|x| x.as_array()) {
                        Some(a) if a.len() == 2 => (a[0].as_u64().unwrap_or(0), a[1].as_u64().unwrap_or(0)),
                        _ => (0, 0),
                    };
                    let cooldown = st["cooldown_until"].get(name)
                        .and_then(|x| x.as_u64())
                        .map(|until| {
                            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
                            until > now
                        })
                        .unwrap_or(false);
                    let used = st["used"].get(name).and_then(|x| x.as_u64()).unwrap_or(0);
                    providers.push(json!({
                        "name": name, "model": p["model"], "priority": p["priority"],
                        "used": used, "budget": p["daily_budget"],
                        "ok": s, "fail": f,
                        "rate": if s + f > 0 { (s as f64 / (s + f) as f64 * 100.0) as i64 } else { -1i64 },
                        "cooldown": cooldown,
                    }));
                }
            }
        }
    }
    json!({"providers": providers, "max_turns": cfg_json["max_turns"], "timeout_s": cfg_json["timeout_s"], "hooks": cfg_json["hooks"]}).to_string()
}

fn read_telemetry() -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(home) = dirs::home_dir() {
        let dir = home.join(".freehand/telemetry");
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let mut ps: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
            ps.sort();
            for p in ps {
                if let Ok(txt) = std::fs::read_to_string(&p) {
                    for line in txt.lines() {
                        if let Ok(v) = serde_json::from_str::<Value>(line) { out.push(v); }
                    }
                }
            }
        }
    }
    out
}

fn telemetry_api() -> String {
    let recs = read_telemetry();
    let mut tasks = 0u64; let mut done = 0u64; let mut turns = 0u64; let mut calls = 0u64;
    let mut in_tok = 0u64; let mut cached = 0u64; let mut files = 0u64;
    let mut prov: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for v in &recs {
        tasks += 1;
        if v["status"].as_str() == Some("done") { done += 1; }
        turns += v["turns"].as_u64().unwrap_or(0);
        calls += v["calls"].as_u64().unwrap_or(0);
        in_tok += v["in_tok"].as_u64().unwrap_or(0);
        cached += v["cached"].as_u64().unwrap_or(0);
        files += v["files_changed"].as_u64().unwrap_or(0);
        if let Some(arr) = v["providers"].as_array() {
            for p in arr { if let Some(n) = p.as_str() { *prov.entry(n.to_string()).or_insert(0) += 1; } }
        }
    }
    let recent: Vec<Value> = recs.iter().rev().take(10).cloned().collect();
    json!({
        "tasks": tasks, "done": done,
        "turns": turns, "calls": calls,
        "in_tok": in_tok, "cached": cached,
        "cache_pct": if in_tok > 0 { (cached as f64 / in_tok as f64 * 100.0) as u64 } else { 0 },
        "files": files,
        "providers": prov,
        "recent": recent,
    }).to_string()
}

fn html_page() -> String {
    r#"<!DOCTYPE html>
<html lang="zh-CN"><head><meta charset="utf-8"><title>freehand-rs 状态面板</title>
<style>
:root{--bg:#0f1115;--card:#1a1d24;--line:#2a2e38;--tx:#e6e8ec;--tx2:#8b919d;--ac:#5B7CFA;--ok:#34A853;--bad:#E5484D}
*{margin:0;padding:0;box-sizing:border-box}
body{font-family:"Microsoft YaHei",system-ui,sans-serif;background:var(--bg);color:var(--tx);padding:20px}
h1{font-size:20px;margin-bottom:4px}h1 b{color:var(--ac)}
.sub{color:var(--tx2);font-size:12px;margin-bottom:16px}
.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(260px,1fr));gap:12px}
.card{background:var(--card);border:1px solid var(--line);border-radius:14px;padding:14px}
.card h2{font-size:13px;color:var(--tx2);margin-bottom:10px;font-weight:600}
.row{display:flex;justify-content:space-between;font-size:12.5px;padding:5px 0;border-bottom:1px dashed var(--line)}
.row:last-child{border-bottom:none}
.pill{font-size:11px;padding:2px 10px;border-radius:999px;background:#242836;color:var(--tx2)}
.ok{color:var(--ok)}.bad{color:var(--bad)}.ac{color:var(--ac)}
table{width:100%;border-collapse:collapse;font-size:12px}
td,th{padding:6px 8px;text-align:left;border-bottom:1px solid var(--line)}
th{color:var(--tx2);font-weight:600}
.bar{height:6px;border-radius:3px;background:#242836;margin-top:6px}
.bar i{display:block;height:100%;border-radius:3px;background:var(--ac)}
button{background:var(--ac);color:#fff;border:none;border-radius:8px;padding:6px 16px;cursor:pointer;font-size:12px}
</style></head><body>
<h1><b>freehand-rs</b> 状态面板</h1>
<div class="sub">只读看板 · 每 10s 自动刷新 · <button onclick="load()">立即刷新</button></div>
<div class="grid" id="cards"></div>
<h2 style="margin:18px 0 8px;font-size:15px">遥测聚合</h2>
<div class="card" id="tele"></div>
<h2 style="margin:18px 0 8px;font-size:15px">最近任务</h2>
<div class="card"><table id="recent"></table></div>
<script>
async function load(){
  const st = await (await fetch('/api/state')).json();
  const te = await (await fetch('/api/telemetry')).json();
  const cards = st.providers.map(p=>{
    const total=p.ok+p.fail, rate=total>0?Math.round(p.ok*100/total)+'%':'—';
    const budget=p.budget>0?p.used+'/'+p.budget:p.used+'(无限制)';
    return `<div class="card"><h2>${p.name} <span class="pill">优先级 ${p.priority}</span></h2>
    <div class="row"><span>模型</span><span>${p.model}</span></div>
    <div class="row"><span>预算</span><span>${budget}</span></div>
    <div class="row"><span>成败</span><span><span class="ok">${p.ok}</span> / <span class="bad">${p.fail}</span> (${rate})</span></div>
    <div class="row"><span>状态</span><span>${p.cooldown?'<span class="bad">冷却中</span>':'<span class="ok">可用</span>'}</span></div></div>`;
  }).join('') + `<div class="card"><h2>运行配置</h2>
  <div class="row"><span>max_turns</span><span>${st.max_turns}</span></div>
  <div class="row"><span>timeout_s</span><span>${st.timeout_s}</span></div>
  <div class="row"><span>hooks</span><span>${st.hooks.on_task_done||st.hooks.on_turn_end?'已配置':'无'}</span></div></div>`;
  document.getElementById('cards').innerHTML = cards;
  const cachePct = te.in_tok>0?Math.round(te.cache_pct):0;
  document.getElementById('tele').innerHTML = `
  <div class="row"><span>任务 / done</span><span>${te.tasks} / <span class="ok">${te.done}</span></span></div>
  <div class="row"><span>轮数 / 工具调用</span><span>${te.turns} / ${te.calls}</span></div>
  <div class="row"><span>token in</span><span>${te.in_tok}</span></div>
  <div class="row"><span>缓存命中</span><span class="ac">${te.cached} (${cachePct}%)</span></div>
  <div class="bar"><i style="width:${cachePct}%"></i></div>
  <div class="row"><span>产物文件</span><span>${te.files}</span></div>
  <div class="row"><span>供应商分布</span><span>${Object.entries(te.providers).map(([k,v])=>k+'×'+v).join(' · ')||'—'}</span></div>`;
  document.getElementById('recent').innerHTML = '<tr><th>时间</th><th>状态</th><th>轮</th><th>任务</th></tr>' +
    te.recent.map(r=>`<tr><td>${(r.ts||'').slice(11,19)}</td><td class="${r.status==='done'?'ok':'bad'}">${r.status}</td><td>${r.turns}</td><td>${(r.prompt||'').slice(0,46)}</td></tr>`).join('');
}
load(); setInterval(load, 10000);
</script></body></html>"#.to_string()
}
