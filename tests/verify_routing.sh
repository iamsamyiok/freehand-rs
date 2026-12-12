#!/bin/bash
# verify_routing.sh — 分流真机验证三连
# T0 内置双源正常路由(魔搭优先) / T2 冷却强制切换 / T3 预算闸跳过
# 依赖: export MODELSCOPE_API_TOKEN 与 OPENROUTER_API_KEY(免费档即可)
set -u
EXE="${FREEHAND_EXE:-./target/release/freehand-rs.exe}"
STATE="$HOME/.freehand/state.json"

[ -f "$EXE" ] || EXE="$(command -v freehand-rs)"
: "${MODELSCOPE_API_TOKEN:?请先 export MODELSCOPE_API_TOKEN}"
: "${OPENROUTER_API_KEY:?请先 export OPENROUTER_API_KEY}"

echo "=== T0: 分流池预览+基础任务(应走魔搭) ==="
rm -f "$STATE"
"$EXE" -p "运行 echo hello-from-freehand 并把输出告诉我" 2>&1 | tail -8

echo; echo "=== T1: state.json 里的用量记录 ==="
cat "$STATE" 2>/dev/null

echo; echo "=== T2: 魔搭冷却中 → 应切 OpenRouter ==="
python -c "
import json, time, os
p = os.path.expanduser('~/.freehand/state.json')
st = {'day': str(int(time.time())//86400), 'used': {'modelscope': 1},
      'cooldown_until': {'modelscope': int(time.time())+3600}}
os.makedirs(os.path.dirname(p), exist_ok=True)
json.dump(st, open(p, 'w'))
"
R=$("$EXE" -p "只回复: routed-to-openrouter" 2>&1 | tail -6)
echo "$R"
echo "$R" | grep -q "openrouter 成功" && echo "[T2 ✓ 冷却切换生效]" || echo "[T2 ✗ 未切换]"

echo; echo "=== T3: 魔搭预算用尽 → 应跳过魔搭 ==="
python -c "
import json, time, os
p = os.path.expanduser('~/.freehand/state.json')
st = {'day': str(int(time.time())//86400), 'used': {'modelscope': 5000}, 'cooldown_until': {}}
os.makedirs(os.path.dirname(p), exist_ok=True)
json.dump(st, open(p, 'w'))
"
R=$("$EXE" -p "只回复: budget-skip-ok" 2>&1 | tail -6)
echo "$R"
echo "$R" | grep -q "预算" && echo "[T3 ✓ 预算闸生效]" || echo "[T3 ✗ 未生效]"

echo; echo "=== 收尾: 清状态 ==="
rm -f "$STATE"
echo "DONE"
