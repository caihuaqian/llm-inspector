#!/bin/bash
# 启动唯一用户态主应用；配置仅转发显式参数，沿用已保存值。
set -euo pipefail
cd "$(dirname "$0")/.."
ARGS=()
DETACH=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --filter|--unknown|--data-dir|--record-host)
      [[ $# -ge 2 ]] || { echo "$1 缺少参数" >&2; exit 1; }
      ARGS+=("$1" "$2"); shift 2 ;;
    --redact) ARGS+=("$1"); shift ;;
    --detach) DETACH=1; shift ;;
    *) echo "未知参数 $1" >&2; exit 1 ;;
  esac
done
APP_BUNDLE="${LIS_APP_BUNDLE:-./macos-app/build/LLM-Inspector.app}"
[[ -d "$APP_BUNDLE" ]] || { echo "应用包不存在：$APP_BUNDLE" >&2; exit 1; }
APP_BUNDLE="$(cd "$APP_BUNDLE" && pwd)"
EXECUTABLE_NAME="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$APP_BUNDLE/Contents/Info.plist")"
APP_EXECUTABLE="$APP_BUNDLE/Contents/MacOS/$EXECUTABLE_NAME"
[[ -x "$APP_EXECUTABLE" ]] || { echo "宿主可执行文件不存在：$APP_EXECUTABLE" >&2; exit 1; }
echo "沿用已保存配置（仅显式参数会覆盖；空过滤配置零捕获）"
echo "启动构建：$APP_BUNDLE"
if [[ "$DETACH" -eq 1 ]]; then
  if [[ ${#ARGS[@]} -gt 0 ]]; then
    open "$APP_BUNDLE" --args "${ARGS[@]}"
  else
    open "$APP_BUNDLE"
  fi
  exit 0
fi
exec "$APP_EXECUTABLE" ${ARGS[@]+"${ARGS[@]}"}
