// mcp.rs — 最小 MCP 客户端(v5.5, C6): stdio JSON-RPC, 配置驱动(config.json mcpServers), 默认关
// 握手: initialize → notifications/initialized → tools/list; 调用: tools/call(60s 超时)
// 工具名命名空间化: mcp_{server}_{tool}, 与内置工具并列进 agent_tools
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::OnceLock;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::Mutex;

struct McpServer {
    name: String,
    stdin: ChildStdin,
    reader: BufReader<ChildStdout>,
    _child: Child,
    next_id: u64,
}

impl McpServer {
    async fn spawn(name: &str, command: &str, args: &[String]) -> Result<McpServer> {
        let mut child = tokio::process::Command::new(command)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("[mcp] 启动失败: {} ({})", name, command))?;
        let stdin = child.stdin.take().context("stdin 缺失")?;
        let stdout = child.stdout.take().context("stdout 缺失")?;
        let mut srv = McpServer {
            name: name.to_string(),
            stdin,
            reader: BufReader::new(stdout),
            _child: child,
            next_id: 1,
        };
        // 握手: initialize
        let init = json!({
            "jsonrpc": "2.0", "id": srv.next_id, "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "freehand-rs", "version": env!("CARGO_PKG_VERSION")}
            }
        });
        srv.next_id += 1;
        srv.request(init, 15).await?;
        srv.send_raw(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await?;
        Ok(srv)
    }

    async fn send_raw(&mut self, v: &Value) -> Result<()> {
        let line = format!("{}\n", v);
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    /// 发请求并等到对应 id 的响应(跳过通知); 超时秒数控制
    async fn request(&mut self, req: Value, timeout_s: u64) -> Result<Value> {
        let id = req["id"].as_u64().unwrap_or(0);
        self.send_raw(&req).await?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_s);
        loop {
            let mut line = String::new();
            let n = match tokio::time::timeout_at(deadline, self.reader.read_line(&mut line)).await {
                Err(_) => anyhow::bail!("[mcp] {} 响应超时({}s)", self.name, timeout_s),
                Ok(Err(e)) => anyhow::bail!("[mcp] {} 读流失败: {}", self.name, e),
                Ok(Ok(n)) => n,
            };
            if n == 0 {
                anyhow::bail!("[mcp] {} 进程提前退出(EOF)", self.name);
            }
            let v: Value = match serde_json::from_str(line.trim()) {
                Ok(v) => v,
                Err(_) => continue, // 非 JSON 行忽略
            };
            if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                if !v["error"].is_null() {
                    anyhow::bail!("[mcp] {} 错误: {}", self.name, v["error"].to_string().chars().take(200).collect::<String>());
                }
                return Ok(v["result"].clone());
            }
            // 通知/其他 id: 跳过
        }
    }

    async fn list_tools(&mut self) -> Result<Vec<Value>> {
        let req = json!({"jsonrpc": "2.0", "id": self.next_id, "method": "tools/list", "params": {}});
        self.next_id += 1;
        let res = self.request(req, 15).await?;
        Ok(res["tools"].as_array().cloned().unwrap_or_default())
    }

    async fn call_tool(&mut self, tool: &str, args: Value) -> Result<String> {
        let req = json!({
            "jsonrpc": "2.0", "id": self.next_id, "method": "tools/call",
            "params": {"name": tool, "arguments": args}
        });
        self.next_id += 1;
        let res = self.request(req, 60).await?;
        let mut text = String::new();
        if let Some(arr) = res["content"].as_array() {
            for c in arr {
                if c["type"].as_str() == Some("text") {
                    if let Some(t) = c["text"].as_str() {
                        text.push_str(t);
                    }
                }
            }
        }
        if text.is_empty() {
            text = res.to_string().chars().take(500).collect();
        }
        Ok(text)
    }
}

// ---------------- 全局注册表 ----------------
struct Registry {
    servers: Vec<McpServer>,
    // namespaced 工具名 → (server, 原始工具名)
    map: HashMap<String, (String, String)>,
    // namespaced 工具 spec(初始化时缓存)
    specs: Vec<Value>,
}

static REG: OnceLock<Mutex<Registry>> = OnceLock::new();

fn reg() -> &'static Mutex<Registry> {
    REG.get_or_init(|| Mutex::new(Registry { servers: Vec::new(), map: HashMap::new(), specs: Vec::new() }))
}

/// config.json mcpServers: {"name": {"command": "...", "args": [...]}}
/// 返回 (连接成功数, 注册工具数)
pub async fn init_from_config(cfg: &crate::config::Config) -> (usize, usize) {
    let mut connected = 0usize;
    let mut tools_n = 0usize;
    {
        let mut reg_l = reg().lock().await;
        for s in &cfg.mcp_servers {
            match McpServer::spawn(&s.name, &s.command, &s.args).await {
                Ok(mut srv) => match srv.list_tools().await {
                    Ok(tools) => {
                        for t in &tools {
                            if let Some(tname) = t["name"].as_str() {
                                let ns = format!("mcp_{}_{}", s.name, tname);
                                reg_l.map.insert(ns.clone(), (s.name.clone(), tname.to_string()));
                                reg_l.specs.push(json!({
                                    "type": "function",
                                    "name": ns,
                                    "description": format!("[mcp:{}] {}", s.name, t["description"].as_str().unwrap_or("MCP tool")),
                                    "parameters": t["inputSchema"].clone(),
                                }));
                                tools_n += 1;
                            }
                        }
                        reg_l.servers.push(srv);
                        connected += 1;
                        eprintln!("[mcp] {} 已连接, {} 个工具", s.name, tools.len());
                    }
                    Err(e) => eprintln!("[mcp] {} tools/list 失败: {}", s.name, e),
                },
                Err(e) => eprintln!("[mcp] {}", e),
            }
        }
    }
    (connected, tools_n)
}

/// 注入进 agent_tools 的工具 spec(命名空间化)
pub async fn tool_specs() -> Vec<Value> {
    let reg_l = reg().lock().await;
    reg_l.specs.clone()
}

pub async fn dispatch(ns_name: &str, args: Value) -> String {
    let target = {
        let reg_l = reg().lock().await;
        reg_l.map.get(ns_name).cloned()
    };
    let (server, tool) = match target {
        Some(t) => t,
        None => return format!("未知 MCP 工具: {}", ns_name),
    };
    let mut reg_l = reg().lock().await;
    let srv = match reg_l.servers.iter_mut().find(|s| s.name == server) {
        Some(s) => s,
        None => return format!("mcp server 未连接: {}", server),
    };
    match srv.call_tool(&tool, args).await {
        Ok(t) => t,
        Err(e) => format!("mcp 工具调用失败: {}", e),
    }
}

pub fn configured_count(cfg: &crate::config::Config) -> usize {
    cfg.mcp_servers.len()
}
