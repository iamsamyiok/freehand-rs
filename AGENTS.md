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
bash tests/verify_routing.sh   # needs MODELSCOPE_API_TOKEN + OPENROUTER_API_KEY
bash tests/task_suite.sh       # 5-tier real-task suite (consumes free quota)
bash tests/perf_bench.sh       # 6-dimension benchmark
```

Every feature change must pass `cargo build --release` + `verify_routing.sh` at minimum.

## Architecture

```
src/main.rs    entry, CLI, run_loop (tool dispatch, stall detection, gate), telemetry
src/config.rs  builtin free-tier providers, config parsing, hooks, mcpServers
src/router.rs  provider pool (circuit breaker/budget/self-learning), API styles, http client
src/session.rs transcript, rule compaction, LLM rolling summary, artifacts
src/tools.rs   shell/file tools (read_file/write_file/edit_file/grep), subtask, truncation, danger rules
src/mcp.rs     MCP client (config-driven, off by default)
src/serve.rs   local read-only dashboard (--serve)
src/ops.rs     notify/telemetry/report/doctor
src/mcpserver.rs  MCP stdio SERVER mode (--mcp-serve)
```

## Conventions

- Single-file philosophy: framework must NOT make task-level decisions; new capability = new tool, not new orchestration.
- Dangerous commands (rm -rf, git push, mkfs, shutdown, registry, npm publish, fork bombs) go through `tools::is_dangerous` gate — keep the list conservative, headless denies by default.
- Tool outputs are truncated at 8 KB (head 6K/tail 1.5K); error lines are never dropped by compaction.
- Every user-facing claim needs evidence (file path / command output / HTTP status). Do not report success without it.
- Module comments are in Chinese; keep them.
- Version bumps: Cargo.toml + header comment in main.rs together.

## Distribution

- GitHub Releases attach the **zero-key** build (never embed real keys into public artifacts).
- Full-key builds are private (cloud drive), never published.
- After release: run `python C:/Tools/announce/announce.py --repo freehand-rs --version <tag> ...` to generate announcement packs.
