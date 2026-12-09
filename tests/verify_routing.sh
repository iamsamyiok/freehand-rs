#!/bin/bash
# freehand-rs v3 分流真机验证三连
# T1 内置双源正常路由(魔搭优先) / T2 冷却强制切换 / T3 预算闸跳过
set -x
EXE="C:/Tools/freehand-rs/target/release/freehand-rs.exe"
STATE="$HOME/.freehand/state.json"

echo "=== T0: 分流池预览+基础任务(应走魔搭) ==="
rm -f "$STATE"
MS="$(grep '^MODELSCOPE_API_TOKEN=' /c/Users/Administrator/.zcode/secrets/api-keys.env | head -1 | cut -d'=' -f2- | cut -d'#' -f1 | tr -d '"' | tr -d ' ')"
export MODELSCOPE_API_TOKEN="$MS"
"$EXE" -p "运行 echo hello-from-freehand 并把输出告诉我" 2>&1 | tail -8

echo; echo "=== T1: state.json 里的用量记录 ==="
cat "$STATE" 2>/dev/null

echo; echo "=== T2: 魔搭冷却中 → 应切 OpenRouter ==="
python -I -c "
import json, time, os
p = os.path.expanduser('~/.freehand/state.json')
st = {'day': str(int(time.time())//86400), 'used': {'modelscope': 1},
      'cooldown_until': {'modelscope': int(time.time())+3600}}
json.dump(st, open(p, 'w'))
"
"$EXE" -p "运行 echo routed-to-openrouter 并告诉我输出" 2>&1 | grep -E "\[route\]|routed" | head -8

echo; echo "=== T3: 魔搭预算用尽 → 应跳过魔搭 ==="
python -I -c "
import json, time, os
p = os.path.expanduser('~/.freehand/state.json')
st = {'day': str(int(time.time())//86400), 'used': {'modelscope': 5000},
      'cooldown_until': {}}
json.dump(st, open(p, 'w'))
"
"$EXE" -p "只回复两个字母 OK" 2>&1 | grep -E "\[route\]|OK" | head -8

echo; echo "=== 收尾: 清状态 ==="
rm -f "$STATE"
echo "DONE"
