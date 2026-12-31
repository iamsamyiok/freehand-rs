# freehand-rs

**English** · [简体中文](README.zh-CN.md)

A minimal Rust coding agent harness — one tool + model-managed context. Faithful Rust rewrite & engineering extension of [microsoft/FreeHand](https://github.com/microsoft/FreeHand)'s "bitter lesson for agents" philosophy. Single 6 MB binary, works entirely on **free API tiers**.

```
You give a task → the LLM autonomously calls tools, edits its own context file, and decides when the task is done.
```

## Why this exists

The insight behind [FreeHand](https://github.com/microsoft/FreeHand) (Microsoft Research, [arXiv:2612.02442](https://arxiv.org/abs/2612.02442)): **an agent's ceiling comes from model self-management, not framework features**. This repo ports that idea to a standalone Rust binary and adds production-grade engineering — without breaking the philosophy: *the framework makes no task-level decisions*.

## Install (v0.6.0+ — pick your channel)

```bash
# GitHub Releases: download per-platform archive, or one-liner installers:
#   Windows (PowerShell):  irm https://github.com/iamsamyiok/freehand-rs/releases/latest/download/freehand-rs-installer.ps1 | iex
#   macOS / Linux (sh):    curl -fsSL https://github.com/iamsamyiok/freehand-rs/releases/latest/download/freehand-rs-installer.sh | sh
cargo install freehand-rs          # crates.io (compiles from source)
npm install -g freehand-rs         # npm sidecar — downloads the right binary for your OS/CPU at install time
pip install freehand-rs            # PyPI shim — same fetch-at-install pattern, SHA256-verified
```

v0.6.0 highlights: built-in Volcano Engine doubao-seed-2.1-turbo provider slot (activate with `ARK_API_KEY`), `/set` wizard inside chat to switch LLM anytime (`/set show` / `/set reset`), auto direct-connect for CN endpoints, doctor now probes ARK.

v0.6.5 highlights: **agent control plane (`ctl`)** — a local daemon with a crash-safe task queue, immediate cancel that kills the whole process tree, per-task sandbox directory and wall-clock budget; LLM request timeout is now configurable (180 s default instead of a hard-coded 600 s); progress-bar noise is stripped from shell output.

## 3-step quick start (beginner-friendly, fill-your-key-and-go)

```bash
# 1. Download freehand-rs.exe from Releases, put it anywhere
# 2. Run the interactive wizard, paste a FREE key (either works):
freehand-rs --setup
#    - OpenRouter: openrouter.ai/keys (free model pool)
#    - ModelScope: modelscope.cn (2000 free calls/day)
#    Keys are saved to ~/.freehand/keys.env — never committed, never bundled.
# 3. Run your first task
freehand-rs -p "run echo hello and tell me the output"
```

Full zero-base tutorial: [docs/TUTORIAL.en.md](docs/TUTORIAL.en.md) · [中文教程](docs/TUTORIAL.md)

> The Windows exe in Releases is a **zero-key build** — you bring your own free keys, your own free quota.

## Features

- **Minimal kernel** — one loop + a small toolset (shell / read_file / write_file / edit_file / grep / subtask); everything else is the model's job
- **Model-managed context** — the transcript file is editable by the model itself; it decides what to keep, shrink, or reorganize
- **Multi-provider routing pool** — priority pool + error-classified retries + circuit breaker + daily budget + **success-rate self-learning reordering** (providers under 40% after 5 samples get demoted)
- **Context freshness** — 85% hard-threshold rule compaction (error lines never dropped) + 70% soft-line LLM rolling summary; old write/edit payloads auto-slimmed
- **Parallel subtasks** — independent sub-work in fresh sessions (depth-guarded), concurrent in one turn
- **Approval gate** — 15 dangerous-command patterns refused in headless mode by default, confirmed interactively, `--yolo` override
- **MCP client** — stdio servers via `mcpServers` config, namespaced as `mcp_{server}_{tool}` (off by default)
- **Agent control plane** — `ctl` subcommands over a local daemon: async submit, status / tail / cancel, per-task sandbox dir, wall-clock budget, crash-safe queue
- **ctlplane protocol** — the control plane above is [ctlplane](https://github.com/iamsamyiok/ctlplane) v0.1 conformant: stable exit codes, single-JSON stdout, JSONL events with `since`, immediate tree-kill cancel, wall-clock budgets, restart reconciliation, capability negotiation via `/api/heartbeat`.
- **Observability** — `--doctor` self-check, `--report` telemetry aggregate, per-turn meter line, `--serve` local dashboard, JSONL event stream per task

## All commands

| Command | What it does |
|---|---|
| `freehand-rs -p "task"` | Headless run (optional ntfy notification, `FREEHAND_NTFY=0` to disable) |
| `freehand-rs -c` | Resume the last session |
| `freehand-rs --setup` | Interactive key wizard (writes `~/.freehand/keys.env`) |
| `freehand-rs --doctor` | Self-check: shell/network/config/keys/free-tier freshness |
| `freehand-rs --report` | Telemetry aggregate: success rate, cache hits, provider mix |
| `freehand-rs --skills <dir> -p …` | Inject skill notes (*.md, SKILL.md first) |
| `freehand-rs --serve [port]` | Read-only local status dashboard |
| `freehand-rs -p … --yolo` | Allow dangerous commands in headless mode |
| `freehand-rs -p … --max-seconds N` | Wall-clock budget per task (default 1800 s from config, `0` = unlimited) |
| `freehand-rs ctl …` | Agent control plane — see below |

## Agent control plane: `freehand-rs ctl`

Other agents (or scripts) drive freehand-rs through a local daemon: submit a task, poll status, tail events, cancel. The daemon starts on demand on first use and listens on `127.0.0.1` only (token in `~/.freehand/daemon.json`).

```bash
freehand-rs ctl submit -p "summarize README.md into 3 bullets"     # async → {"task_id":…, "state":"queued", …}
freehand-rs ctl submit -p "…" --wait                               # blocks; stdout = one JSON with the final state
freehand-rs ctl submit -p "…" --workdir /abs/project --max-seconds 600
freehand-rs ctl status <id> | tail <id> | wait <id> | list | cancel <id>
freehand-rs ctl up | down | heartbeat
```

- **Exit codes** (stable contract): `0` ok · `1` task failed / cancelled / over budget · `2` daemon unreachable · `3` wait timed out (task still alive) · `4` usage error or task not found
- **stdout is always a single JSON document** — safe to pipe into `jq` or a script; progress receipts go to stderr
- **Every task gets its own working directory** — default sandbox `~/.freehand/work/<task_id>/`; pass `--workdir <absolute path>` to work on an existing project
- **Wall-clock budget** — a task stops at `--max-seconds` (default `task_timeout_s` = 1800 s, `0` = unlimited) with final state `timeout`
- **Cancel is immediate** — `ctl cancel` aborts the running LLM call or tool within about a second and kills the whole process tree
- **Crash-safe queue** — on restart, tasks left `running` / `queued` by a dead daemon are marked `failed` (`interrupted: true`) and are **never** re-run silently; resubmit if needed
- **Events** — `~/.freehand/tasks/<id>/events.jsonl` (`turn_start`, `llm_try`, `llm_error`, `route_switch`, `llm_done`, `tool_call` with a ≤200-char redacted summary, `tools_done`, `task_stop`, `task_end`); snapshot in `status.json`

## Configuration (optional)

`~/.freehand/config.json`:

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

- `llm_timeout_s` — per-LLM-request timeout in seconds (a provider may override it with its own `llm_timeout_s`); `task_timeout_s` — default wall-clock budget per task, `0` = unlimited
- Set `FREEHAND_CONFIG=/path/to/other.json` to use a different config file (multi-profile / testing)

## Security model

- Headless: dangerous commands **refused by default** (`--yolo` to allow)
- Interactive: per-command `[y/N]` confirmation
- Keys live only in your local `keys.env`; Release binaries are zero-key builds

## Tests

```bash
cargo test                      # unit tests (pure functions, no network)
bash tests/verify_routing.sh   # routing: ledger / cooldown failover / budget gate
bash tests/task_suite.sh       # 5-tier tasks: correctness + latency/token
bash tests/perf_bench.sh       # 6-dimension benchmark
```

## Origin & design disclosure (honest)

- **Upstream idea**: this project is an independent **Rust rewrite + engineering extension** of [microsoft/FreeHand](https://github.com/microsoft/FreeHand) (Microsoft Research, MIT, [paper](https://arxiv.org/abs/2612.02442)). The system prompt faithfully reproduces FreeHand's ~120-word prompt.md. Community alternatives: [TokenCode](https://github.com/yzfly/TokenCode) and others.
- **Design logic**: the framework does exactly three things — ① execute the tool calls the model asks for, ② persist an editable context file, ③ feed a per-turn meter back. Everything else (planning, memory, compaction strategy) is decided by the model inside the loop.
- **Extension boundary**: routing pool, approval gate, file tools, parallel subtasks, MCP, telemetry — all added as *optional, default-minimal* layers that never make task-level decisions.
- **Affiliation**: not affiliated with Microsoft; MIT-licensed; credit and thanks to the FreeHand team for publishing the design.

## License

MIT


## Ecosystem (iamsamyiok)

| Project | What it is |
|---|---|
| [learning-harness](https://github.com/iamsamyiok/learning-harness) | Python agent harness: learning is a proposal, deterministic acceptance, evidence-graded memory ([PyPI](https://pypi.org/project/learning-harness/)) |
| [agents-chat-cli](https://github.com/iamsamyiok/agents-chat) | Multi-agent group-chat CLI (npm) |
| [llm-resilience](https://www.npmjs.com/package/llm-resilience) | Zero-dependency LLM resilience layer for agents |
| [skillhub](https://github.com/iamsamyiok/skillhub) | Curated agent skills collection |

All MIT-licensed, local-first, free-model friendly.
