#!/bin/bash
# lis-off.sh — LIS（llm-inspector）透明捕获紧急恢复脚本
#
# 场景：capture 拦截了不该拦的流量（比如全机）导致断网时，执行本脚本恢复直连。
# 用法：bash scripts/lis-off.sh   （停止 root 的系统扩展时可能要求输入密码）
#
# 原理（从轻到重）：
#   1. 杀掉 llm-inspector CLI（capture 后端，unix socket 的服务端）
#   2. 杀掉 Mitmproxy Redirector 宿主 app
#   3. 杀掉系统扩展进程（root，走 sudo 兜底）+ 删除 socket 文件
#   4. 直连探测验证；仍不通时给出手动收尾路径
#
# 注意：pkill 模式都避开了对脚本自身/调用 shell 的误杀
#   - CLI 用精确进程名 llm-inspector（-x），不用 -f 全命令行匹配
#   - 扩展用 /Library/SystemExtensions/ 路径前缀匹配，本脚本路径不可能含有它

set -u

# 直连探测（强制不走代理，两个源互为备份）
probe() {
    curl --noproxy '*' -s -m 4 -o /dev/null http://www.baidu.com && return 0
    curl --noproxy '*' -s -m 4 -o /dev/null http://captive.apple.com && return 0
    return 1
}

say() { printf '\n\033[1;36m==>\033[0m %s\n' "$*"; }

say "0/4 检查当前网络"
if probe; then
    echo "网络当前正常（仍继续清理 LIS 残留进程）"
else
    echo "⚠️  断网状态，开始恢复"
fi

say "1/4 停止 llm-inspector CLI（capture 后端）"
if pgrep -x llm-inspector >/dev/null 2>&1; then
    pkill -x llm-inspector && echo "已停止 llm-inspector"
else
    echo "llm-inspector 未在运行"
fi
# 顺带清掉可能残留的测试二进制（cargo test 拉起的 llm_inspector_* 进程）
pkill -f "llm_inspector_" 2>/dev/null && echo "已清掉残留测试进程" || true

say "2/4 停止 Mitmproxy Redirector 宿主 app"
if pgrep -x "Mitmproxy Redirector" >/dev/null 2>&1; then
    pkill -x "Mitmproxy Redirector" && echo "已停止宿主 app"
else
    echo "宿主 app 未在运行"
fi

say "3/4 停止系统扩展（root 进程，可能需要 sudo）"
if pgrep -f "/Library/SystemExtensions/.*mitmproxy" >/dev/null 2>&1; then
    if pkill -f "/Library/SystemExtensions/.*mitmproxy" 2>/dev/null; then
        echo "已停止扩展进程"
    else
        echo "普通权限停不掉，用 sudo 再试（会提示输入密码）："
        sudo pkill -f "/Library/SystemExtensions/.*mitmproxy" && echo "已停止扩展进程"
    fi
else
    echo "扩展进程未在运行"
fi
rm -f /tmp/mitmproxy-spike
echo "已清理 /tmp/mitmproxy-spike"

sleep 2

say "4/4 验证网络"
if probe; then
    echo "✅ 网络已恢复"
    echo "（扩展仍是 activated 状态，下次 capture 启动会再次生效——这是预期行为）"
    exit 0
fi

cat <<'EOF'

❌ 网络仍未恢复，按顺序手动收尾：
  1) 系统设置 → 通用 → 登录项与扩展 → 网络扩展（允许来自：）
     → 把 mitmproxy 相关项关掉
  2) 仍不行：重启机器
  3) 恢复后把现象/时间点告诉 Claude，排查根因（脚本只救急不治病）
EOF
exit 1
