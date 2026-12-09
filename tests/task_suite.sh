#!/bin/bash
# freehand-rs v4.1 长短任务全集实测 — 五梯级,效果(正确性)+性能(时延/token)双评估
EXE="C:/Tools/freehand-rs/target/release/freehand-rs.exe"
LOG=/c/Users/Administrator/AppData/Local/Temp/fhr_tasks
rm -rf "$LOG"; mkdir -p "$LOG"
CFG="$HOME/.freehand/config.json"
[ -f "$CFG" ] && mv "$CFG" "$CFG.bench-bak" && BAKED=1
MS="$(grep '^MODELSCOPE_API_TOKEN=' /c/Users/Administrator/.zcode/secrets/api-keys.env | head -1 | cut -d'=' -f2- | cut -d'#' -f1 | tr -d '"' | tr -d ' ')"
OR="$(grep '^OPENROUTER_KEY_DKDFBAN=' /c/Users/Administrator/.zcode/secrets/api-keys.env | head -1 | cut -d'=' -f2- | cut -d'#' -f1 | tr -d '"' | tr -d ' ')"
export MODELSCOPE_API_TOKEN="$MS" OPENROUTER_API_KEY="$OR"
clean() { rm -f "$HOME/.freehand/state.json"; }
now_ms() { python -I -c "import time; print(int(time.time()*1000))"; }
metric() { # $1=err文件 → "轮数|token"
  T=$(grep -oE "^\\[[0-9]+\\] turn" "$1" | wc -l)
  K=$(grep -oE "in [0-9]+ \(cached [0-9]+\) \| out [0-9]+" "$1" | tail -1)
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
R=$("$EXE" -p "创建 C:/Users/Administrator/AppData/Local/Temp/tc_demo.txt 写入 1 到 10 每行一个数字; 再追加 11 到 15; 最后统计总行数告诉我" 2>"$LOG/tc.err")
E=$(now_ms); M=$(metric "$LOG/tc.err")
REAL=$(wc -l < /c/Users/Administrator/AppData/Local/Temp/tc_demo.txt 2>/dev/null)
OK=✗; [ "$REAL" = "15" ] && OK=✓
echo "  ${OK} 答: $(echo "$R"|tail -c 40|tr '\n' ' ') | 实际文件行数: $REAL | $((E-S))ms | $M"

echo; echo "=== T-D 长任务(系统信息收集+写报告, 5轮+) ==="
clean; S=$(now_ms)
R=$("$EXE" -p "收集本机信息: CPU 逻辑核数(wmic 或 /proc)、总内存、当前日期, 全部写入 C:/Users/Administrator/AppData/Local/Temp/td_report.txt(每项一行), 然后用一句话总结" 2>"$LOG/td.err")
E=$(now_ms); M=$(metric "$LOG/td.err")
EXIST=✗; [ -f /c/Users/Administrator/AppData/Local/Temp/td_report.txt ] && EXIST=✓
LINES=$(wc -l < /c/Users/Administrator/AppData/Local/Temp/td_report.txt 2>/dev/null)
echo "  ${EXIST} 报告文件 $LINES 行 | 总结: $(echo "$R"|tail -c 60|tr '\n' ' ') | $((E-S))ms | $M"

echo; echo "=== T-E 长任务带计算(前100素数之和, 真值=24133) ==="
clean; S=$(now_ms)
R=$("$EXE" -p "写一个 python 脚本保存到 C:/Users/Administrator/AppData/Local/Temp/te_prime.py, 计算前 100 个素数之和, 运行它, 把结果告诉我" 2>"$LOG/te.err")
E=$(now_ms); M=$(metric "$LOG/te.err")
OK=✗; echo "$R" | grep -q "24133" && OK=✓
echo "  ${OK} 答: $(echo "$R"|tail -c 40|tr '\n' ' ') | $((E-S))ms | $M"

echo; echo "=== T-F 优化前后对比(多轮任务, 与 v4 基线 2轮3.2s/3轮7.3s 同款) ==="
clean; S=$(now_ms)
"$EXE" -p "创建文件 C:/Users/Administrator/AppData/Local/Temp/tf_a.txt 写入 1 到 20 每行一个数字, 然后统计行数告诉我" 2>"$LOG/tf1.err"
E=$(now_ms)
echo "  同款2-3轮任务: $((E-S))ms | $(metric "$LOG/tf1.err")"

[ "$BAKED" = 1 ] && mv "$CFG.bench-bak" "$CFG"
clean
echo "=== TASKS_DONE ==="
