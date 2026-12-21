LLM Inspector for Windows (x64) - 快速上手指南 / Quick Start Guide
====================================================================

[中文说明]

1. 启动与驱动授权
   双击运行 `LLM Inspector.exe`（安装包版可直接使用桌面或开始菜单快捷方式）。
   首次启动会请求一次 Windows UAC 管理员权限，用于拉起瘦捕获组件 `lis-capture-windows.exe`
   加载微软 WHQL 签名的 WinDivert 内核包过滤驱动（兼容 Windows 11 默认开启的“内存完整性 / HVCI”）。
   退出主程序后，内核句柄 0 毫秒自动释放，不修改系统全局代理注册表、不留任何残留。

2. 三步开启观测（在界面右上角进入「设置 / Settings」）
   (1) 根证书信任：打开「在系统证书库中信任此根证书」开关（若运行在 Node/Electron 类智能体如
       Claude Code / WorkBuddy 下，建议同时打开第二行 `NODE_EXTRA_CA_CERTS` 开关，并重启目标应用）。
   (2) 添加目标进程：在「监听规则」中添加进程名，例如：
       `msedge`、`chrome`、`codex`、`claude`、`ollama`（无需带 `.exe`，保存后对新连接即时生效；
       浏览器如已有长连接，刷新页面或重开浏览器即可）。
   (3) 可选网页方言插件：标准 LLM API（Anthropic / OpenAI / Gemini）开箱即用；如需解析网页版
       ChatGPT 或 Gemini 对话，请下载独立方言包（`web-chatgpt-*.zip` / `web-gemini-*.zip`），
       在「方言插件」卡片点击「导入插件 (.zip)」导入。

--------------------------------------------------------------------

[English Guide]

1. Launch & UAC Authorization
   Double-click `LLM Inspector.exe` (or use the Desktop / Start Menu shortcut).
   Approve the one-time Windows UAC prompt so the thin helper `lis-capture-windows.exe` can load
   the Microsoft WHQL-signed WinDivert packet filter driver (compatible with Windows 11 HVCI /
   Memory Integrity). When LLM Inspector exits, all kernel handles close automatically with zero
   system proxy registry changes left behind.

2. Three Steps to Start Observing (open "Settings" in the top-right corner)
   (1) Trust Local Root CA: Toggle ON "Trust this Root CA in System Certificate Store" (and toggle ON
       `NODE_EXTRA_CA_CERTS` for Node.js / Electron agents such as Claude Code, then restart the target app).
   (2) Add Target Processes: Add process names such as `msedge`, `chrome`, `codex`, `claude`, `ollama`.
       Refresh existing browser tabs or restart the target app so new TCP connections enter capture.
   (3) Optional Web Dialect Plugins: Standard LLM APIs (Anthropic / OpenAI / Gemini) work out of the box.
       To inspect ChatGPT Web or Gemini Web conversations, download the standalone dialect plugin
       (`web-chatgpt-*.zip` / `web-gemini-*.zip`) and click "Import Plugin (.zip)" under Dialect Plugins.

--------------------------------------------------------------------

[Third-Party Notice - WinDivert]
This distribution dynamically links and bundles unmodified official binaries of WinDivert 2.2.2
(`WinDivert.dll` and Microsoft WHQL-signed `WinDivert64.sys`), licensed under the GNU Lesser
General Public License v3.0 (LGPL-3.0-or-later). See `WinDivert-LICENSE.txt` and
https://reqrypt.org/windivert.html for details and WinDivert source code availability.
