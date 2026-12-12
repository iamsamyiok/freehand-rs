// mcpserver.rs — v5.7 MCP stdio SERVER 模式(agent 原生分发)
// freehand-rs --mcp-serve: 让任何 MCP 客户端(Claude Desktop/Cursor/ZCode)把
// freehand-rs 当作"可委托执行任务的 agent 工具"调用。
// 工具: freehand_run_task(委托任务, 分钟级) / freehand_doctor(自检)
use anyhow::Result;
use serde_json::{json, Value};
use std::io::Write;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_NAME: &str = "freehand-rs";

fn tools_spec() -> Vec<Value> {
    vec![
        json!({
            "name": "freehand_run_task",
            "description": "Delegate a coding/task-execution job to the freehand-rs agent (a minimal headless coding agent with shell + file tools + grep). LONG-RUNNING: may take 1-10 minutes. The agent refuses dangerous commands unless the host environment allows them. Provide a fully self-contained prompt.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": {"type": "string", "description": "Complete self-contained task instructions"},
                    "timeout_s": {"type": "integer", "description": "default 900"}
                },
                "required": ["prompt"]
            }
        }),
        json!({
            "name": "freehand_doctor",
            "description": "Run freehand-rs self-check (shell/network/config/keys/free-tier freshness) and return the diagnostic report.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }),
    ]
}

async fn run_tool(name: &str, args: &Value) -> Result<String> {
    let exe = std::env::current_exe()?;
    match name {
        "freehand_run_task" => {
            let prompt = args["prompt"].as_str().unwrap_or("").to_string();
            if prompt.is_empty() {
                return Ok("freehand_run_task: prompt is required".into());
            }
            let timeout = args["timeout_s"].as_u64().unwrap_or(900);
            let child = tokio::process::Command::new(exe)
                .arg("-p").arg(&prompt)
                .env("FREEHAND_DEPTH", "1")
                .env("FREEHAND_NTFY", "0") // MCP 调用不重复推送
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn();
            let mut child = child.map_err(|e| anyhow::anyhow!("spawn: {e}"))?;
            let res = tokio::time::timeout(std::time::Duration::from_secs(timeout), child.wait_with_output()).await;
            match res {
                Err(_) => Ok(format!("freehand_run_task: TIMEOUT after {timeout}s")),
                Ok(Err(e)) => Ok(format!("freehand_run_task: failed: {e}")),
                Ok(Ok(out)) => {
                    let text = format!("{}\n{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr));
                    let t = text.trim();
                    if t.chars().count() > 8000 {
                        let head: String = t.chars().take(4000).collect();
                        let tail: String = t.chars().skip(t.chars().count() - 3800).collect();
                        Ok(format!("{head} […省略…]\n{tail}"))
                    } else if t.is_empty() {
                        Ok("[agent returned empty]".into())
                    } else {
                        Ok(t.to_string())
                    }
                }
            }
        }
        "freehand_doctor" => {
            // 复用 --doctor: 起子进程拿到诊断报告
            let child = tokio::process::Command::new(exe)
                .arg("--doctor")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn();
            let mut child = child.map_err(|e| anyhow::anyhow!("spawn: {e}"))?;
            let res = tokio::time::timeout(std::time::Duration::from_secs(60), child.wait_with_output()).await;
            match res {
                Err(_) => Ok("freehand_doctor: TIMEOUT".into()),
                Ok(Ok(out)) => Ok(String::from_utf8_lossy(&out.stdout).trim().to_string()),
                Ok(Err(e)) => Ok(format!("freehand_doctor: failed: {e}")),
            }
        }
        other => Err(anyhow::anyhow!("unknown tool: {other}")),
    }
}

fn ok_result(id: u64, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn err_result(id: u64, code: i64, msg: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}})
}

pub async fn serve() -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut stdout = std::io::stdout();
    eprintln!("[freehand-rs] MCP stdio server ready");
    let _ = stdout.flush();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 { break; } // EOF
        let req: Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let id = req.get("id").and_then(|x| x.as_u64()).unwrap_or(0);
        let method = req.get("method").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let resp = if method == "initialize" {
            ok_result(id, json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")}
            }))
        } else if method == "notifications/initialized" || method.starts_with("notifications/") {
            continue; // 通知不回包
        } else if method == "tools/list" {
            ok_result(id, json!({"tools": tools_spec()}))
        } else if method == "tools/call" {
            let name = req["params"]["name"].as_str().unwrap_or("").to_string();
            let args = req["params"]["arguments"].clone();
            match run_tool(&name, &args).await {
                Ok(text) => json!({"jsonrpc": "2.0", "id": id, "result": {
                    "content": [{"type": "text", "text": text}], "isError": false
                }}),
                Err(e) => json!({"jsonrpc": "2.0", "id": id, "result": {
                    "content": [{"type": "text", "text": format!("error: {e}")}], "isError": true
                }})
            }
        } else if method == "ping" {
            ok_result(id, json!({}))
        } else {
            err_result(id, -32601, &format!("method not found: {method}"))
        };
        let out = serde_json::to_string(&resp)? + "\n";
        stdout.write_all(out.as_bytes())?;
        stdout.flush()?;
    }
    Ok(())
}
