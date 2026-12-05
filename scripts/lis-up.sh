#!/bin/bash
# lis-up.sh —— 激活/重启 LLM Inspector 扩展会话
# 用法：bash scripts/lis-up.sh [--filter agy,codex,claude,Edge] [--unknown full]
# 默认 filter="agy,codex,claude,Edge"（本机 CLI 智能体测试配置）
set -euo pipefail
cd "$(dirname "$0")/.."

FILTER="agy,codex,claude,Edge"
UNKNOWN="full"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --filter) FILTER="$2"; shift 2 ;;
    --unknown) UNKNOWN="$2"; shift 2 ;;
    *) echo "未知参数 $1" >&2; exit 1 ;;
  esac
done

./macos-app/build/LLM-Inspector.app/Contents/MacOS/LLM-Inspector --filter "$FILTER" --unknown "$UNKNOWN"
