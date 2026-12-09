#!/bin/bash
# freehand-rs v4 性能基准 v2 — 隔离 HOME(全新用户形态), 六维度真机实测
EXE="C:/Tools/freehand-rs/target/release/freehand-rs.exe"
ISO=/c/Users/Administrator/AppData/Local/Temp/fhr_iso
LOG=/c/Users/Administrator/AppData/Local/Temp/fhr_perf
rm -rf "$ISO" "$LOG"; mkdir -p "$ISO/.freehand" "$LOG"
CFG="$HOME/.freehand/config.json"
[ -f "$CFG" ] && mv "$CFG" "$CFG.bench-bak" && BAKED=1
STATE="$HOME/.freehand/state.json"
MS="$(grep '^MODELSCOPE_API_TOKEN=' /c/Users/Administrator/.zcode/secrets/api-keys.env | head -1 | cut -d'=' -f2- | cut -d'#' -f1 | tr -d '"' | tr -d ' ')"
OR="$(grep '^OPENROUTER_KEY_DKDFBAN=' /c/Users/Administrator/.zcode/secrets/api-keys.env | head -1 | cut -d'=' -f2- | cut -d'#' -f1 | tr -d '"' | tr -d ' ')"
export MODELSCOPE_API_TOKEN="$MS" OPENROUTER_API_KEY="$OR"

freeze_all() {
  python -I -c "
import json, time, os
p = r'C:/Users/Administrator/.freehand/state.json'
st = {'day': str(int(time.time())//86400), 'used': {},
      'cooldown_until': {'modelscope': int(time.time())+3600, 'openrouter': int(time.time())+3600}}
os.makedirs(os.path.dirname(p), exist_ok=True)
json.dump(st, open(p, 'w'))
"
}
freeze_ms() {
  python -I -c "
import json, time, os
p = r'C:/Users/Administrator/.freehand/state.json'
st = {'day': str(int(time.time())//86400), 'used': {'modelscope': 5000}, 'cooldown_until': {}}
os.makedirs(os.path.dirname(p), exist_ok=True)
json.dump(st, open(p, 'w'))
"
}
clean_state() { rm -f "$STATE"; }
now_ms() { python -I -c "import time; print(int(time.time()*1000))"; }

echo "=== B1: 冷启动+路由开销(全新用户, 首跑) + 全冷却秒败(3次) ==="
# 1a: 全新用户首跑全冷却 → 纯启动开销
freeze_all
S=$(now_ms); "$EXE" -p "hi" >/dev/null 2>"$LOG/b1a.err"; E=$(now_ms)
echo "  首跑全冷却秒败: $((E-S)) ms  (应≈纯启动+路由)"
head -3 "$LOG/b1a.err" | sed 's/^/    /'
# 1b: 暖启动(2,3 次)
for i in 2 3; do
  freeze_all
  S=$(now_ms); "$EXE" -p "hi" >/dev/null 2>/dev/null; E=$(now_ms)
  echo "  暖启动全冷却 #$i: $((E-S)) ms"
done

echo; echo "=== B2: 魔搭简单任务单轮(3次) ==="
for i in 1 2 3; do
  clean_state
  S=$(now_ms)
  R=$("$EXE" -p "只回复: 测试$i" 2>"$LOG/b2_$i.err")
  E=$(now_ms)
  TURN=$(grep -oE "elapsed [0-9]+s" "$LOG/b2_$i.err" | tail -1)
  TOK=$(grep -oE "in [0-9]+ \(cached [0-9]+\)" "$LOG/b2_$i.err" | tail -1)
  WHO=$(grep -oE "✓ [a-z]+" "$LOG/b2_$i.err" | head -1)
  echo "  #$i: 墙钟 $((E-S)) ms | $TURN | $TOK | $WHO | 答: $(echo "$R" | head -c 24)"
done

echo; echo "=== B3: OpenRouter 简单任务(魔搭预算逼切, 2次) ==="
for i in 1 2; do
  freeze_ms
  S=$(now_ms)
  R=$("$EXE" -p "只回复: 测试$i" 2>"$LOG/b3_$i.err")
  E=$(now_ms)
  TURN=$(grep -oE "elapsed [0-9]+s" "$LOG/b3_$i.err" | tail -1)
  SWITCH=$(grep -c "跳过" "$LOG/b3_$i.err")
  echo "  #$i: 墙钟 $((E-S)) ms | $TURN | 路由跳过 $SWITCH 次 | 答: $(echo "$R" | head -c 24)"
done

echo; echo "=== B4: 多轮 bash 工具任务(魔搭, 2次) ==="
for i in 1 2; do
  clean_state
  S=$(now_ms)
  "$EXE" -p "创建文件 C:/Users/Administrator/AppData/Local/Temp/fhr_bench_$i.txt 写入 1 到 20 每行一个数字, 然后统计行数告诉我" 2>"$LOG/b4_$i.err"
  E=$(now_ms)
  TURNS=$(grep -oE "^\\[[0-9]+\\] turn" "$LOG/b4_$i.err" | wc -l)
  CTX=$(grep -oE "ctx ~[0-9]+" "$LOG/b4_$i.err" | tail -1)
  echo "  #$i: 墙钟 $((E-S)) ms | LLM 轮 $TURNS | 末轮 $CTX tok"
done

echo; echo "=== B5: 内存占用(bash sleep 8 任务运行中采样) ==="
clean_state
"$EXE" -p "运行 sleep 8 然后回复 done" >"$LOG/b5.out" 2>/dev/null &
BPID=$!
sleep 6
PS_MEM=$(powershell -NoProfile -Command "Get-Process freehand-rs -ErrorAction SilentlyContinue | Select-Object -First 1 | ForEach-Object { '{0:N1}' -f (\$_.WorkingSet64/1MB) }" 2>/dev/null)
PS_CPU=$(powershell -NoProfile -Command "Get-Process freehand-rs -ErrorAction SilentlyContinue | Select-Object -First 1 | ForEach-Object { '{0:N1}' -f (\$_.CPU) }" 2>/dev/null)
wait $BPID
echo "  运行中 RSS: ${PS_MEM:-n/a} MB | CPU 累计: ${PS_CPU:-n/a} s | 尾输出: $(tail -1 "$LOG/b5.out" | head -c 20)"

echo; echo "=== B6: state.json 落盘完整性与大小 ==="
ls -la "$STATE" 2>/dev/null | awk '{print "  大小:", $5, "bytes"}'
python -I -c "
import json
d = json.load(open(r'C:/Users/Administrator/.freehand/state.json'))
print('  JSON 合法 | 记账:', d.get('used'))
"
[ "$BAKED" = 1 ] && mv "$CFG.bench-bak" "$CFG" && echo "config.json 已恢复"
echo "=== BENCH_DONE ==="
