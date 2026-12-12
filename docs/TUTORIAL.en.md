# freehand-rs Beginner Tutorial (English)

> Zero-base, 3 steps. The only thing you configure is a free API key.

## Step 0 — Download & run

1. Grab `freehand-rs.exe` from the [Releases page](https://github.com/iamsamyiok/freehand-rs/releases) (~6 MB, portable, no installer)
2. Put it in a folder you like (e.g. `D:\tools\`)
3. If Windows shows a **SmartScreen** warning: click "More info" → "Run anyway" (normal for unsigned small tools; the source is open for review)

> Tip: use a terminal (open PowerShell in the exe folder, run `.\freehand-rs.exe`) — double-clicking opens a console that closes when idle.

## Step 1 — Fill your free key (the only configuration)

```
.\freehand-rs.exe --setup
```

The wizard asks two questions (both free, Enter skips):

| Prompt | Where to get it | Free quota |
|---|---|---|
| OpenRouter API Key | [openrouter.ai/keys](https://openrouter.ai/keys) → sign up → Create Key | Free model pool |
| ModelScope Token (recommended) | [modelscope.cn](https://modelscope.cn) → sign up → avatar → Access Tokens | **2000 calls/day** |

It writes `~/.freehand/keys.env` — that's your key file.

> ⚠️ **Security**: this file holds your keys. Don't share it, don't screenshot it, don't commit it.
> Manual alternative: create `keys.env` next to the exe with two lines:
> ```
> OPENROUTER_API_KEY=your-key
> MODELSCOPE_API_TOKEN=your-token
> ```

## Step 2 — First task

```
.\freehand-rs.exe --doctor
```
Self-check first: all green = ready.

```
.\freehand-rs.exe -p "run the command echo hello-freehand and tell me the output"
```
`-p` = headless: the agent plans, calls tools, and exits when done.

```
.\freehand-rs.exe
```
No arguments = interactive mode. Type `exit` to quit.

## Step 3 — Daily drivers

| Command | Purpose |
|---|---|
| `-p "task"` | One-shot task |
| `-c` | Continue last session |
| `--skills <dir> -p "task"` | Feed your own .md skill notes |
| `--report` | Historical stats (success rate / cache hit / provider mix) |
| `--serve 7788` | Browser dashboard at http://127.0.0.1:7788 |
| `--doctor` | Run this when anything looks wrong |

## How it works (one paragraph)

The binary does three things only: send your conversation to the LLM → execute the tool calls it asks for (run commands / read-write files / search) → append results to the context. **Planning, memory management and context trimming are done by the model itself** — it can even edit its own context file. That's the "minimal harness" philosophy: the framework makes no decisions.

## FAQ

**Q: The console window flashes and closes on double-click?**
A: Expected — interactive mode needs input. Open a terminal in the exe folder instead.

**Q: "Dangerous command was blocked"?**
A: That's the approval gate (delete/push/registry patterns). If it's really what you want, answer `y` in interactive mode, or add `--yolo` in scripts.

**Q: "All LLM providers unavailable"?**
A: Run `--doctor`. Usual causes: wrong/missing key, or your network needs a proxy (the tool uses system networking).

**Q: Free quota exhausted?**
A: ModelScope resets 2000 calls/day automatically; OpenRouter free pool refreshes daily. Configure both — they fail over to each other automatically.

**Q: Uninstall?**
A: Delete the exe folder + `~/.freehand/`. No registry writes, no services, no leftovers.

**Q: Is my key safe?**
A: Keys stay in your local `keys.env`. The tool only sends **conversation content** to your model provider (how LLMs work). Release binaries are zero-key builds.

## Advanced (optional)

See the [README](../README.md): custom provider pools, hooks, MCP servers, strong-model fallback tier, ntfy notifications.
中文版教程: [TUTORIAL.md](TUTORIAL.md)
