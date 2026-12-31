# AGENTS.md

Guidance for AI coding agents working in this repository.

## Build

```bash
cargo build --release          # produces target/release/freehand-rs.exe (+ -cli.exe)
```

- Windows/MSVC toolchain. If linking fails with `kernel32.lib` not found, set INCLUDE/LIB/CC env (Windows Kits 10.0.22621.0) or add `[target.x86_64-pc-windows-msvc] linker = <msvc link.exe path>` to `.cargo/config.toml`.
- crates.io is replaced by rsproxy in `~/.cargo/config.toml`; publish with `cargo publish --registry crates-io --allow-dirty` (may need IPv4 hosts pinning + Chrome User-Agent behind some proxies).

## Test

```bash
cargo test                    # unit tests: pure functions, no network, must stay green
bash tests/verify_routing.sh   # needs MODELSCOPE_API_TOKEN + OPENROUTER_API_KEY
bash tests/task_suite.sh       # 5-tier real-task suite (consumes free quota)
bash tests/perf_bench.sh       # 6-dimension benchmark
```

Every feature change must pass `cargo build --release` + `cargo test` + `verify_routing.sh` at minimum.

## Architecture

```
src/main.rs    entry, CLI, run_loop (tool dispatch, stop-signal preemption, stall detection, gate), telemetry
src/config.rs  builtin free-tier providers, config parsing (llm_timeout_s / task_timeout_s), hooks, mcpServers
src/router.rs  provider pool (circuit breaker/budget/self-learning), API styles, http client, retry/switch events
src/session.rs transcript, rule compaction, LLM rolling summary, artifacts
src/tools.rs   shell/file tools (read_file/write_file/edit_file/grep), subtask, truncation, progress cleanup, danger rules
src/mcp.rs     MCP client (config-driven, off by default)
src/serve.rs   local read-only dashboard (--serve)
src/ops.rs     notify/telemetry/report/doctor
src/mcpserver.rs  MCP stdio SERVER mode (--mcp-serve)
src/events.rs  task context (cancel flag, wall-clock deadline, workdir), JSONL event bus, status.json, redaction, orphan reconcile
src/daemon.rs  resident daemon (--daemon): HTTP control plane, serial queue, per-task reload, startup reconcile, immediate exit on shutdown
src/ctl.rs     control-plane client: submit/status/tail/wait/list/cancel/up/down, stable exit codes, handle-list spawn
```

## Conventions

- Single-file philosophy: framework must NOT make task-level decisions; new capability = new tool, not new orchestration.
- Dangerous commands (rm -rf, git push, mkfs, shutdown, registry, npm publish, fork bombs) go through `tools::is_dangerous` gate — keep the list conservative, headless denies by default.
- Tool outputs are truncated at 8 KB (head 6K/tail 1.5K); error lines are never dropped by compaction.
- Every user-facing claim needs evidence (file path / command output / HTTP status). Do not report success without it.
- Module comments are in Chinese; keep them.
- Version bumps: Cargo.toml + header comment in main.rs together.
- Control plane invariants (learned the hard way, 2026-12 bench):
  - Stop signals (cancel / wall-clock budget) must be awaited **inside** shell/subtask futures so the whole process tree is killed; an outer `select!` only drops the future and kills the direct child.
  - Daemon shutdown ends with `std::process::exit(0)` after writing terminal states — never rely on runtime drop (a stuck blocking thread makes it hang forever → zombie).
  - `ctl up` spawns the daemon with a `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` allow-list; plain `Command::spawn` leaks the caller's pipes and hangs `| jq` / `capture_output`.
  - Startup reconcile marks orphaned `running`/`queued` tasks as failed(interrupted) and never re-runs them.
  - `ctl` stdout is exactly one JSON document; exit codes 0/1/2/3/4 are a stable contract.

## Distribution

- GitHub Releases attach the **zero-key** build (never embed real keys into public artifacts).
- Full-key builds are private (cloud drive), never published.
- After release: run `python C:/Tools/announce/announce.py --repo freehand-rs --version <tag> ...` to generate announcement packs.

## ctlplane 协议(2026-12-30)

- daemon/ctl 实现公开规范 [ctlplane](https://github.com/iamsamyiok/ctlplane) v0.1：改 daemon API 前先读该规范——退出码、stdout 单 JSON、事件信封 {seq,ts,type,data}、取消杀树、重启对账、heartbeat 的 protocol_version/capabilities 都是规范面, 不许随手改。
- daemon 任务带 session_id(未指定=每任务独立), 会话目录 sess-<session_id>; status.json 的 session_id 兜底读 tasks_root/<id>/session.txt。
