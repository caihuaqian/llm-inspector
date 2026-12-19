#!/bin/bash
# 菜单图标从同一份矢量源生成，避免发布资源与预览轮廓不一致。
set -euo pipefail
cd "$(dirname "$0")/.."
LIS_ICON_TMP="$(mktemp -d "${TMPDIR:-/tmp}/lis-status-icon.XXXXXX")"
trap 'rm -rf "$LIS_ICON_TMP"' EXIT
swiftc -module-cache-path "$LIS_ICON_TMP/module-cache" \
  macos-app/Sources/StatusBarIcon.swift macos-app/Tools/RenderStatusBarIcon.swift \
  -o "$LIS_ICON_TMP/render"
if [[ $# -eq 0 ]]; then
  "$LIS_ICON_TMP/render" ui/src-tauri/icons/status-template.png
else
  "$LIS_ICON_TMP/render" "$@"
fi
