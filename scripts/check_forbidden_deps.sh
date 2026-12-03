#!/usr/bin/env bash
# §7 红线断言：禁止参考项目进入依赖树（18 号 MVP 验收复用此脚本）
set -euo pipefail
cd "$(dirname "$0")/.."

status=0
if cargo tree --workspace -e normal,build 2>/dev/null | grep -qiE 'hudsucker|mitmproxy|claude[-_]tap'; then
    echo "FAIL: forbidden dependency found in cargo tree"
    cargo tree --workspace -e normal,build | grep -iE 'hudsucker|mitmproxy|claude[-_]tap' || true
    status=1
else
    echo "OK: no forbidden dependencies (hudsucker / mitmproxy / claude-tap)"
fi
exit $status
