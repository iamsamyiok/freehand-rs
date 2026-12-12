#!/bin/bash
# task_suite.sh — 长短任务全集实测: 五梯级, 效果(正确性)+性能(时延/token)双评估
# 依赖: export MODELSCOPE_API_TOKEN 与 OPENROUTER_API_KEY
set -u
EXE="${FREEHAND_EXE:-./target/release/freehand-rs.exe}"
LOG="${FREEHAND_TEST_LOG:-$HOME/.freehand-tests/tasks}"
CFG="$HOME/.freehand/config.json"
[ -f "$CFG" ] && mv "$CFG" "$CFG.bench-bak" && BAKED=1
: "${MODELSCOPE_API_TOKEN:?请先 export MODELSCOPE_API_TOKEN}"
: "${OPENROUTER_API_KEY:?请先 export OPENROUTER_API_KEY}"
mkdir -p "$LOG"
clean() { rm -f "$HOME/.freehand/state.json"; }
now_ms() { python -c "import time; print(int(time.time()*1000))"; }
# Windows 进程用的路径(传给 -p 任务里的绝对路径)
TMPW="${FREEHAND_TMPW:-$(cygpath -m "${TMP:-/tmp}" 2>/dev/null || echo "$HOME/.freehand-tests/tmp")}"
TMPU="$(cygpath -u "$TMPW" 2>/dev/null || echo "$TMPW")"
metric() { # $1=err文件 → 轮数|token
  T=$(grep -oE "^\[[0-9]+\] turn" "$1" 2>/dev/null | wc -l)
  K=$(grep -oE "in [0-9]+ \(cached [0-9]+\) \| out [0-9]+" "$1" 2>/dev/null | tail -1)
  echo "LLM轮=$T | $K"
}

echo "=== T-A 短问答(无工具, 3次一致性) ==="
for i in 1 2 3; do
  clean; S=$(now_ms)
  R=$("$EXE" -p "9.11 和 9.9 哪个大? 只回答结论,两个字" 2>"$LOG/ta_$i.err")
  E=$(now_ms); M=$(metric "$LOG/ta_$i.err")
  OK=✗; echo "$R" | grep -q "9.9" && OK=✓
  echo "  #$i ${OK} 答: $(echo "$R"|head -c 20) | $((E-S))ms | $M"
done

echo; echo "=== T-B 单工具轮(uname) ==="
clean; S=$(now_ms)
R=$("$EXE" -p "运行 uname -s 并把输出原样告诉我" 2>"$LOG/tb.err")
E=$(now_ms); M=$(metric "$LOG/tb.err")
echo "  答: $(echo "$R"|head -c 60) | $((E-S))ms | $M"

echo; echo "=== T-C 多轮工具(写10行→追加5行→统计, 验证=15) ==="
clean; S=$(now_ms)
R=$("$EXE" -p "创建 $TMPW/tc_demo.txt 写入 1 到 10 每行一个数字; 再追加 11 到 15; 最后统计总行数告诉我" 2>"$LOG/tc.err")
E=$(now_ms); M=$(metric "$LOG/tc.err")
REAL=$(wc -l < "$TMPU/tc_demo.txt" 2>/dev/null)
OK=✗; [ "$REAL" = "15" ] && OK=✓
echo "  ${OK} 答: $(echo "$R"|tail -c 40|tr '\n' ' ') | 实际文件行数: $REAL | $((E-S))ms | $M"

echo; echo "=== T-D 长任务(系统信息收集+写报告, 5轮+) ==="
clean; S=$(now_ms)
R=$("$EXE" -p "收集本机信息: CPU 逻辑核数、总内存、当前日期, 全部写入 $TMPW/td_report.txt(每项一行), 然后用一句话总结" 2>"$LOG/td.err")
E=$(now_ms); M=$(metric "$LOG/td.err")
EXIST=✗; [ -f "$TMPU/td_report.txt" ] && EXIST=✓
LINES=$(wc -l < "$TMPU/td_report.txt" 2>/dev/null)
echo "  ${EXIST} 报告文件 $LINES 行 | 总结: $(echo "$R"|tail -c 60|tr '\n' ' ') | $((E-S))ms | $M"

echo; echo "=== T-E 长任务带计算(前100素数之和, 真值=24133) ==="
clean; S=$(now_ms)
R=$("$EXE" -p "写一个 python 脚本保存到 $TMPW/te_prime.py, 计算前 100 个素数之和, 运行它, 把结果告诉我" 2>"$LOG/te.err")
E=$(now_ms); M=$(metric "$LOG/te.err")
OK=✗; echo "$R" | grep -q "24133" && OK=✓
echo "  ${OK} 答: $(echo "$R"|tail -c 40|tr '\n' ' ') | $((E-S))ms | $M"

echo; echo "=== T-F 优化前后对比(多轮任务基线) ==="
clean; S=$(now_ms)
"$EXE" -p "创建文件 $TMPW/tf_a.txt 写入 1 到 20 每行一个数字, 然后统计行数告诉我" 2>"$LOG/tf1.err"
E=$(now_ms)
echo "  同款2-3轮任务: $((E-S))ms | $(metric "$LOG/tf1.err")"

[ "${BAKED:-0}" = 1 ] && mv "$CFG.bench-bak" "$CFG"
clean
echo "=== TASKS_DONE ==="
