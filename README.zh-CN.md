# freehand-rs

[English](README.md) · **简体中文**

极简 Rust agent harness —— 忠实复刻 Freehand 式 "code mode" 哲学：**一个 shell 工具 + 模型自管上下文**，零框架、零依赖链、单二进制 6MB。

```
你给任务 → LLM 在一个循环里自主调用工具、读写自己的上下文文件、直到它认为任务完成
```

## 特性

- **极简内核**：一个循环 + 少量工具（shell / read_file / write_file / edit_file / grep / subtask），其余全交给模型自己管理
- **模型自管上下文**：对话转写文件(transcript.json)对模型可编辑——它自己决定删什么、留什么
- **多供应商分流池**：优先级池 + 错误分类重试 + 熔断冷却 + 日配额预算 + **成功率自学习重排序**（≥5 样本且 <40% 的供应商自动降级）
- **上下文保鲜**：85% 硬阈值规则压缩（错误行永不丢）+ 70% 软线 LLM 滚动摘要；老轮次 write/edit 的全文自动瘦身
- **子任务并行**：subtask 在全新会话执行（深度防套娃），同轮多个子任务并发跑
- **审批门禁**：15 类危险命令（rm -rf / git push / mkfs / 注册表…）无头默认拦截、交互逐条确认、`--yolo` 放行
- **Agent 控制面**：`ctl` 子命令驾驭本地常驻 daemon——异步提交、状态/事件/取消、每任务独立沙箱目录、墙钟预算、崩溃安全队列
- **可观测**：`--doctor` 自检（bash/网络/配置/密钥/免费档新鲜度）、`--report` 遥测聚合（成功率/缓存命中/供应商分布）、每轮 meter 行、每任务 JSONL 事件流
- **零配置起步**：内置 OpenRouter 免费档兜底 + 环境变量注入 ModelScope 主力档

## 安装(v0.6.1+, 四渠道任选)

```bash
# GitHub Releases: 按平台下载压缩包, 或一键安装器
#   Windows (PowerShell):  irm https://github.com/iamsamyiok/freehand-rs/releases/latest/download/freehand-rs-installer.ps1 | iex
#   macOS / Linux (sh):    curl -fsSL https://github.com/iamsamyiok/freehand-rs/releases/latest/download/freehand-rs-installer.sh | sh
cargo install freehand-rs          # crates.io(源码编译)
npm install -g freehand-rs         # npm sidecar, 装时自动拉对应平台二进制
pip install freehand-rs            # PyPI shim, 同款拉取模式(SHA256 校验)
```

v0.6.1 亮点: 每轮计量行显示服务供应商名; `/set` 改为"编辑当前值"语义(回车即沿用); 内置火山 doubao 供应商槽(设 `ARK_API_KEY` 即激活); 国内端点自动直连。

v0.6.5 亮点: **Agent 控制面 `ctl`**——本地常驻 daemon，任务队列崩溃安全、取消即时生效(杀整棵进程树)、每任务独立沙箱目录与墙钟预算; LLM 请求超时改为可配(默认 180s，原硬编码 600s); shell 输出自动剔除进度条刷屏。

## 快速开始

```bash
# 1. 设置免费 key（任一即可起步）
export MODELSCOPE_API_TOKEN=...    # 魔搭每日 2000 次免费
export OPENROUTER_API_KEY=...      # OpenRouter 免费档

# 2. 直接跑任务（无头模式）
freehand-rs -p "写一个 python 脚本统计当前目录各类型文件数量并运行它"

# 3. 交互模式
freehand-rs
```

## 全部命令

| 命令 | 说明 |
|---|---|
| `freehand-rs -p "任务"` | 无头执行，结束推 ntfy 通知（`FREEHAND_NTFY=0` 关） |
| `freehand-rs -c` | 续接最近会话 |
| `freehand-rs` | 交互模式 |
| `freehand-rs --doctor` | 自检：bash/网络/配置/密钥/免费档新鲜度 |
| `freehand-rs --report` | 遥测聚合报告 |
| `freehand-rs --skills <目录> -p …` | 注入技能说明（目录下 *.md，SKILL.md 优先） |
| `freehand-rs --serve [端口]` | 本地只读状态面板（供应商健康/遥测/最近任务） |
| `freehand-rs -p … --yolo` | 危险命令放行（无头模式默认拦截） |
| `freehand-rs -p … --max-seconds N` | 每任务墙钟预算（默认取配置 1800 秒，`0`=不限） |
| `freehand-rs ctl …` | Agent 控制面——见下节 |

## Agent 控制面：`freehand-rs ctl`

让别的 agent（或脚本）驾驭 freehand-rs：提交任务、查状态、跟事件、取消。daemon 首次使用时自动拉起，只监听 `127.0.0.1`（令牌在 `~/.freehand/daemon.json`）。

```bash
freehand-rs ctl submit -p "把 README 总结成 3 条"                     # 异步 → {"task_id":…, "state":"queued", …}
freehand-rs ctl submit -p "…" --wait                                 # 阻塞到终态; stdout = 单个终态 JSON
freehand-rs ctl submit -p "…" --workdir /绝对路径/项目 --max-seconds 600
freehand-rs ctl status <id> | tail <id> | wait <id> | list | cancel <id>
freehand-rs ctl up | down | heartbeat
```

- **退出码**（稳定契约）：`0` 成功 · `1` 任务失败/被取消/超预算 · `2` daemon 不可达 · `3` 等待超时（任务仍在跑） · `4` 用法错误或任务不存在
- **stdout 恒为单个 JSON**——可直接管道给 `jq`/脚本；过程性回执走 stderr
- **每任务独立工作目录**——默认沙箱 `~/.freehand/work/<task_id>/`；`--workdir <绝对路径>` 指向现成项目
- **墙钟预算**——到 `--max-seconds` 即停（默认 `task_timeout_s`=1800 秒，`0`=不限），终态 `timeout`
- **取消即时生效**——`ctl cancel` 约 1 秒内中止运行中的 LLM 调用或工具，并杀掉整棵进程树
- **崩溃安全队列**——daemon 重启时，上一实例遗留的 `running`/`queued` 任务标记为 `failed`（`interrupted: true`），**绝不**静默重跑；需要就重新提交
- **事件**——`~/.freehand/tasks/<id>/events.jsonl`（`turn_start`/`llm_try`/`llm_error`/`route_switch`/`llm_done`/`tool_call`(≤200 字符脱敏摘要)/`tools_done`/`task_stop`/`task_end`）；快照在 `status.json`

## 配置（可选）

`~/.freehand/config.json`：

```json
{
  "providers": [
    {"name": "modelscope", "api_base": "https://api-inference.modelscope.cn/v1",
     "api_key_env": "MODELSCOPE_API_TOKEN", "model": "deepseek-ai/DeepSeek-V4.1-Flash",
     "priority": 1, "daily_budget": 1900, "window_tokens": 131072}
  ],
  "max_turns": 500,
  "llm_timeout_s": 180,
  "task_timeout_s": 1800,
  "hooks": {"on_task_done": "echo done >> ~/freehand.log"},
  "mcpServers": {"my-server": {"command": "python", "args": ["server.py"]}}
}
```

- 供应商按 `priority` 升序尝试，失败按错误类别重试/熔断/切换
- `llm_timeout_s`：单次 LLM 请求超时秒数（供应商级可单独覆盖）；`task_timeout_s`：每任务墙钟预算默认值，`0`=不限
- `FREEHAND_CONFIG=/path/to/other.json` 可指向另一份配置（多套配置/测试隔离）
- `hooks`：任务完成/每轮结束的钩子命令（环境变量注入状态）
- `mcpServers`：MCP stdio 服务器，工具以 `mcp_{server}_{tool}` 命名并入工具集

## 安全模型

- 无头模式：危险命令**默认拒绝**（需 `--yolo`）
- 交互模式：危险命令逐条 `[y/N]` 确认
- 子会话继承 yolo 设置但永不推送嵌套通知

## 测试

```bash
cargo test                      # 单元测试(纯函数, 不联网)
bash tests/verify_routing.sh   # 分流三连：记账/冷却切换/预算闸
bash tests/task_suite.sh       # 五梯级任务：正确性+性能双评估
bash tests/perf_bench.sh       # 六维性能基准
```

## 设计说明

为什么只有一个 bash 工具起步？——参考 Claude Code "code mode" 的核心洞察：**能力上限来自模型的自我管理而非框架的功能堆叠**。框架只做三件事：执行工具调用、持久化可编辑上下文、把计量反馈给模型。其余一切（计划、记忆、压缩策略）都是模型在循环里自己完成。

本仓库在此基础上做了工程化扩展（多供应商容错、审批门禁、遥测），但严格保持"框架不做决策"的边界。

## License

MIT

- **ctlplane 协议** — 上面的控制面符合 [ctlplane](https://github.com/iamsamyiok/ctlplane) v0.1：退出码契约、stdout 单 JSON、JSONL 事件流(since 语义)、即时杀树取消、墙钟预算、重启对账、心跳能力协商。
