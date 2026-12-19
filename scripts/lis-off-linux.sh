#!/bin/bash
# LIS Linux 捕获恢复脚本（85 号）——出问题时全量拆除，恢复直连。
# 用法：bash lis-off-linux.sh   （幂等；服务器上 root）
set -u

echo "== LIS Linux 捕获拆除 =="

# 1. 杀捕获进程（精确名，绝不 pkill -f 自伤）
pkill -x llm-inspector && echo "已停 llm-inspector" || echo "llm-inspector 未运行"

# 2. 删 TUN（连带内核回收其路由）
ip link del lis0 2>/dev/null && echo "已删 lis0" || echo "lis0 不存在"

# 3. 删 v6 策略规则（表路由随设备回收）
ip -6 rule del oif lis0 lookup 1783940182 priority 14285 2>/dev/null \
  && echo "已删 v6 规则" || echo "v6 规则不存在"

# 4. 卸 eBPF（fd 方式挂的随进程退出自动 detach；列出确认）
if command -v bpftool >/dev/null 2>&1; then
  bpftool cgroup show /sys/fs/cgroup 2>/dev/null | head -5
fi

echo "== 完成：目标进程流量已恢复直连 =="
