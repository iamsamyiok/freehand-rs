# freehand-rs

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
- **可观测**：`--doctor` 自检（bash/网络/配置/密钥/免费档新鲜度）、`--report` 遥测聚合（成功率/缓存命中/供应商分布）、每轮 meter 行
- **零配置起步**：内置 OpenRouter 免费档兜底 + 环境变量注入 ModelScope 主力档

## 新手三步上手（填 K 即用）

```bash
# 第 1 步: 下载 exe 放到任意文件夹(见 Releases)
# 第 2 步: 运行配置向导, 填入免费 Key(OpenRouter/魔搭任一, 每日2000次免费)
freehand-rs --setup
# 第 3 步: 跑第一个任务
freehand-rs -p "运行 echo hello 并把输出告诉我"
```

> 零基础图文教程: [docs/TUTORIAL.md](docs/TUTORIAL.md) — 含 SmartScreen 解锁、Key 获取渠道、FAQ。
> Key 存本机 `~/.freehand/keys.env`(向导自动生成), 也可用环境变量。

## 快速开始(环境变量方式)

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
  "hooks": {"on_task_done": "echo done >> ~/freehand.log"},
  "mcpServers": {"my-server": {"command": "python", "args": ["server.py"]}}
}
```

- 供应商按 `priority` 升序尝试，失败按错误类别重试/熔断/切换
- `hooks`：任务完成/每轮结束的钩子命令（环境变量注入状态）
- `mcpServers`：MCP stdio 服务器，工具以 `mcp_{server}_{tool}` 命名并入工具集

## 安全模型

- 无头模式：危险命令**默认拒绝**（需 `--yolo`）
- 交互模式：危险命令逐条 `[y/N]` 确认
- 子会话继承 yolo 设置但永不推送嵌套通知

## 测试

```bash
bash tests/verify_routing.sh   # 分流三连：记账/冷却切换/预算闸
bash tests/task_suite.sh       # 五梯级任务：正确性+性能双评估
bash tests/perf_bench.sh       # 六维性能基准
```

## 设计说明

为什么只有一个 bash 工具起步？——参考 Claude Code "code mode" 的核心洞察：**能力上限来自模型的自我管理而非框架的功能堆叠**。框架只做三件事：执行工具调用、持久化可编辑上下文、把计量反馈给模型。其余一切（计划、记忆、压缩策略）都是模型在循环里自己完成。

本仓库在此基础上做了工程化扩展（多供应商容错、审批门禁、遥测），但严格保持"框架不做决策"的边界。

## 来源与设计披露（如实）

- **思想来源**: 本项目是 [microsoft/FreeHand](https://github.com/microsoft/FreeHand)（微软研究院, MIT, [论文 arXiv:2612.02442](https://arxiv.org/abs/2612.02442)）所提出的极简 agent harness 模式——"一个循环 + 一个 bash 工具 + 模型自管上下文"——的 **Rust 独立重写与工程化扩展**。系统提示词忠实复刻 Freehand 的 prompt.md(约 120 词), 社区中亦有 TokenCode 等同源实现可对照。
- **设计逻辑**: 框架只做三件事——①执行模型要求的工具调用 ②持久化模型可编辑的上下文文件 ③把每轮计量(token/缓存/耗时)反馈给模型。**计划、记忆、压缩策略全部由模型在循环内自行决策**, 框架不做任何任务级决策。
- **工程扩展边界**: 在不破坏上述哲学的前提下, 本仓库 added 多供应商容错池(熔断/预算/自学习)、审批门禁、文件工具、并行子任务、MCP 接入、遥测面板——全部以"可关闭、默认极简"方式叠加。
- **关系声明**: 与 microsoft/FreeHand 无隶属关系; 遵循其 MIT 许可; 感谢其公开的设计思想。

## License

MIT
