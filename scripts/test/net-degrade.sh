#!/bin/bash
# net-degrade.sh —— 本机网络劣化模拟（dnctl/pfctl dummynet）
# 用途：70 号"差网下 localhost 被扩展拖慢"的本地复现（无需真实差网环境）
#
# 用法（on/off/status 需要 sudo）：
#   sudo bash scripts/test/net-degrade.sh on [preset]   # 默认 very-bad
#     blackout   100% 丢包（等效断外网——TCP 全挂起，S1 复现首选）
#     very-bad   50% 丢包 + 800ms 延迟 + 256Kbit 带宽（断网级差网）
#     loss       30% 丢包 + 400ms 延迟
#     lag        纯 600ms 高延迟（不丢包）
#   sudo bash scripts/test/net-degrade.sh off           # 恢复（回系统 pf 默认 + 清管道）
#   bash scripts/test/net-degrade.sh status             # 看当前管道
#
# 注意：
#   - on 会替换 pf 规则集（写入 skip lo0——环回不受影响，正是 70 号要的条件）
#   - off 执行 pfctl -f /etc/pf.conf 恢复系统默认；若你平时自订了 pf 规则请自行重载
#   - 复现协议（配套 #flows 流观测页）：
#       1. lis-up 起扩展，开 http://localhost:5174/#flows
#       2. sudo bash scripts/test/net-degrade.sh on blackout
#       3. Chrome/Edge 开几个外网页面（制造挂起流风暴）
#       4. 观察活流堆积 + age 告警；同时 curl -w '%{time_total}\n' -o /dev/null http://localhost:5173
#       5. sudo bash scripts/test/net-degrade.sh off 收工
set -euo pipefail

PRESET="${2:-very-bad}"
case "$PRESET" in
  blackout) ARGS=(plr 1.0) ;;
  very-bad) ARGS=(plr 0.5 delay 800 bandwidth 256Kbit) ;;
  loss)     ARGS=(plr 0.3 delay 400) ;;
  lag)      ARGS=(delay 600) ;;
  *) echo "未知 preset：$PRESET（blackout|very-bad|loss|lag）" >&2; exit 1 ;;
esac

case "${1:-}" in
  on)
    dnctl pipe 1 config "${ARGS[@]}"
    { echo "set skip on lo0"          # 环回不受劣化——70 号场景的关键条件
      echo "dummynet out proto tcp from any to any pipe 1"
      echo "dummynet in proto tcp from any to any pipe 1"
    } | pfctl -f -
    pfctl -E 2>/dev/null || true      # 已启用时不报错
    echo "✅ 网络劣化已开启 [$PRESET: ${ARGS[*]}]（环回不受影响）"
    echo "   恢复：sudo bash $0 off"
    ;;
  off)
    dnctl -q flush 2>/dev/null || true
    pfctl -f /etc/pf.conf 2>/dev/null || true
    echo "✅ 已恢复（管道清空 + 系统默认 pf 规则）"
    ;;
  status)
    dnctl 2>&1 | head -20
    pfctl -s info 2>/dev/null | head -3 || echo "（status 详情需 sudo）"
    ;;
  *)
    echo "用法：sudo bash $0 on [blackout|very-bad|loss|lag] | off | status" >&2
    exit 1
    ;;
esac
