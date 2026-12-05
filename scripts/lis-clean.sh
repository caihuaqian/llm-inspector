#!/bin/bash
# lis-clean.sh —— 彻底清除本机已安装的 LLM Inspector 系统扩展（干净重装前的三连）
# 用法：sudo bash scripts/lis-clean.sh
#
# 三个动作：
#   1. 杀扩展进程（SIGTERM 会被信号处理吞掉，必须 -9）
#   2. 注销 systemextensionsctl 注册记录
#   3. 清 /Library/SystemExtensions 下的暂存 bundle
#
# 说明：
#   - "Cannot getLocalizedStringForKey" 警告是残留记录解析失败，无害
#   - 历史遗留的 [terminated waiting to uninstall on reboot] 记录重启后自动消失，
#     不影响重装，无需处理
#   - 清完用 scripts 里的宿主命令重新激活（可能需要在系统设置里再批准一次）
set -euo pipefail

if [[ $EUID -ne 0 ]]; then
  echo "需要 sudo 运行：sudo bash scripts/lis-clean.sh" >&2
  exit 1
fi

EXT_ID="dev.llminspector.app.network-extension"

echo "==> 1/3 杀扩展进程"
pkill -9 -f "dev.llminspector" 2>/dev/null && echo "    已杀" || echo "    无进程"

echo "==> 2/3 注销注册记录"
systemextensionsctl uninstall - "$EXT_ID" 2>/dev/null && echo "    已注销" || echo "    无记录或已注销"

echo "==> 3/3 清暂存 bundle"
shopt -s nullglob
dirs=(/Library/SystemExtensions/*/dev.llminspector*)
if [[ ${#dirs[@]} -gt 0 ]]; then
  rm -rf "${dirs[@]}"
  echo "    已清 ${#dirs[@]} 个目录"
else
  echo "    无暂存"
fi

echo "==> 完成。残留记录（重启后自动清除，不影响重装）："
systemextensionsctl list 2>/dev/null | grep llminspector | grep -c terminated || true
