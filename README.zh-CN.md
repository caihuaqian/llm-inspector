# 织语 · LLM Inspector (LIS)

[English](./README.md) · **简体中文**　|　[下载（Gitee）](https://gitee.com/tlaic/llm-inspector/releases) · [GitHub Releases](https://github.com/caihuaqian/llm-inspector/releases) · [快速开始](#快速开始macos) · [自定义网关与方言插件](#自定义网关与方言插件) · [工作原理](#工作原理) · [隐私与卸载](#隐私与撤销授权) · [更新日志](./CHANGELOG.md)

![LLM Inspector · 操作系统级透明 LLM 观测器](./docs/images/readme-banner.png)

**织语 · LLM Inspector（简称 `LIS`）在操作系统层按进程透明捕获 LLM 调用——把 CLI 智能体、IDE 与网页 AI 对话收进同一份本地视图。**

选中 `claude`、`codex`、IDE 或浏览器进程，即可查看实际发往模型的 System 指令、工具定义、思维链、工具回传与缓存命中率；**无需修改 Base URL、无需配置应用代理、无需接入 SDK 或安装浏览器扩展**。数据仅存于本机 `~/.llm-inspector/`。

> **平台支持**：**macOS 12+**（Apple Silicon & Intel，当前正式发行） · [Linux eBPF](./docs/04-runtime-linux.md)（ARM64 实验阶段） · [Windows](./docs/05-runtime-windows.md)（规划中）

---

## 它和现有工具有什么不同？

| 常见路线（代表项目） | 典型局限 | **LLM Inspector 的做法** |
| --- | --- | --- |
| **SDK 埋点 / 网关改地址**<br>（Langfuse、LiteLLM 等） | 需改代码或替换 Base URL；写死端点的商业 CLI / IDE 无法接入 | **OS 级按进程透明接管**（macOS NetworkExtension），目标应用零配置、保持原连接地址 |
| **显式代理 / 专用启动器**<br>（[claude-tap](https://github.com/liaohch3/claude-tap)、[ccglass](https://github.com/jianshuo/ccglass)、[mitmproxy](https://docs.mitmproxy.org/stable/concepts/modes/#local-capture)） | 需套启动命令或要求客户端遵循 `HTTP_PROXY`；强校验证书的周边接口易报错 | **按进程精准分流 + 拒签自动熔断 + Node 证书兼容**，非目标进程与强校验接口原样直连 |
| **读本地会话文件 / 浏览器插件**<br>（[Tacket](https://github.com/maddiedreese/tacket) 等） | 会话文件看不到真实发出的 System、工具定义与缓存命中；网页端需装浏览器扩展 | **直接还原真实网络载荷 + 可热插拔 [JS 方言包](#自定义网关与方言插件)**，API 调用与 ChatGPT / Gemini 网页对话同屏查看 |
| **Linux eBPF 内核探针**<br>（[AgentSight](https://github.com/eunomia-bpf/agentsight)） | 仅支持 Linux，受限于目标 TLS 运行库形态 | **原生支持 macOS 桌面与终端生态**，并对百轮长会话做 **Blob + Delta 增量去重存储** |

![调用记录中同时显示 Codex、Claude Code、ChatGPT 网页版和 Gemini 网页版](./docs/images/overview.png)

<details>
<summary>展开示例 #36 · 点开单次调用能看到什么？（工具命令 → 失败断言 → 模型分析）</summary>

编程助手执行了 `cargo test --test cart`。在下一轮请求里，工具结果回传了断言失败明细（预期运费 `0`，实际收取 `5`）。在详情抽屉中可按 `System / 用户 / 工具调用 / 工具结果 / 思维链` 筛选，也可直接搜索 `cart.rs` 定位上下文。

![调用详情示例，展示测试命令、失败断言和模型解释](./docs/images/calls.png)

</details>

---

## 快速开始（macOS）

1. **安装应用**：从 [Gitee Releases](https://gitee.com/tlaic/llm-inspector/releases) 或 [GitHub Releases](https://github.com/caihuaqian/llm-inspector/releases) 下载对应芯片的 `.dmg`（Apple Silicon 选 `arm64`，Intel 选 `x86_64`），将 `LLM-Inspector.app` 拖入 **`/Applications`** 后从应用程序目录启动。
2. **批准透明接管**：按 macOS 提示允许 **网络扩展** 与 **本机透明代理（VPN）配置**（仅用于本机按进程转交连接，不改变目标服务地址）。
3. **信任本地根证书**：在 **运行设置 → 根证书与运行时信任** 开启「系统根证书（登录钥匙串）」（请先阅读[隐私与撤销授权](#隐私与撤销授权)）。
   - *Electron / Node 桌面应用（如 Cursor、WorkBuddy、VS Code）*：若应用跳过系统钥匙串，可同时开启下一行「Node / Electron 桌面应用兼容（`NODE_EXTRA_CA_CERTS`）」并重开一次目标应用。
4. **添加监听目标**：在 **运行设置 → 监听目标** 添加实际发起联网的程序名（如 `codex`），点击「保存并应用」（空列表不接管任何连接；已建立的旧连接需重开目标应用或新建连接后生效）。

---

## 自定义网关与方言插件

[方言开发指南](./docs/dialects/README.md) · [插件包与路由](./docs/dialects/routing.md) · [JS 回调与内置函数](./docs/dialects/runtime.md) · [emit 字段与多轮关联](./docs/dialects/emit.md) · [离线回放](./docs/dialects/testing.md)

标准协议（**Anthropic Messages**、**OpenAI Responses 含 WebSocket**、**OpenAI Chat Completions**、**Google Gemini**）开箱即用。对于自研内部网关或非标准流式接口，LIS 通过独立的 **JavaScript 方言包（`.zip`）** 在 QuickJS 沙箱内按需解析，新增或升级解析器无需重编译主程序。

![方言包由 manifest.json 和 index.js 组成，可在运行时加载](./docs/images/dialect-plugin.png)

官方主仓与安装包不内置任何具体商业网站方言：

1. 参考仓库内的教学模板 [`dialects/example-sse.manifest.json`](./dialects/example-sse.manifest.json) 与 [`dialects/example-sse.js`](./dialects/example-sse.js) 编写自定义解析器（或获取外部社区 `.zip` 方言包），一键打包：
   ```bash
   bash scripts/pack-dialects.sh   # 输出 dist/dialects/<id>-<version>.zip
   ```
2. 在 **运行设置 → 方言插件（Dialects）** 点击「导入方言包（.zip）」，可随时查看源码、修改匹配域名/路径、启停或热升级。
3. 将实际负责联网的客户端或浏览器进程加入「监听目标」并保存，新发起的对话即可与 CLI / IDE 调用同屏查看（接口未返回用量时 Token 显示为 `0` 或 `—`）。

---

## 工作原理

![以 macOS 为例，从应用进程经 NetworkExtension 到本地 Rust 引擎和存储](./docs/images/how-it-works.png)

- **按进程分流**：[macOS NetworkExtension](./docs/03-runtime-macos.md) 按进程名 / 路径正则 / PID 匹配连接，非目标进程直接放行，无需注入目标进程。
- **全链路协议透传与解析**：本机终止 TLS 后边转发边解析，兼容 HTTP/1.1、HTTP/2、SSE、WebSocket 以及上游 HTTP CONNECT / SOCKS5 [代理链路](./docs/06-proxy-chain-capture-insertion.md)；遇到证书钉扎自动熔断旁路，不阻断业务请求。
- **长会话增量去重**：消息正文按归一化哈希做 **Blob 去重**，多轮历史命中共同前缀时仅在 `delta` 中记录新增项并串联前驱调用，百轮 Agent 循环也不会重复膨胀磁盘（详见[观测与存储管线](./docs/02-observation-pipeline.md)）。

---

## 排查问题

| 现象 | 排查方向 |
| --- | --- |
| **「流观测」里没有目标进程** | 检查菜单栏是否处于「暂停观测」、系统扩展是否已批准、规则是否命中实际联网的子进程名或路径。 |
| **有连接但无明文内容** | 检查目标运行时是否信任本地根证书（Node / Electron 应用开启兼容开关后需重开），以及域名是否命中「TLS 免解密绕过」或自动熔断。 |
| **有请求但无结构化对话** | 到「未识别 LLM / Unknown」查看原始样本，核对协议路由表（`routes.json`）或方言插件版本。 |

---

## 隐私与撤销授权

- **仅观测你有权检查的进程**：根证书信任范围覆盖当前登录用户；监听浏览器时可能接触同进程访问的其他站点流量。
- **全量数据留在本机**：数据库 `traces.sqlite`、正文 `blobs/` 与本地 CA 私钥均位于 `~/.llm-inspector/`，无任何云端上报。记录可能含源码、提示词、认证头或 Cookie；分享前可用 CLI `export --redact` 脱敏并人工复核。「未识别流量记录」设为 `NONE` 仅关闭未知流量采样，已识别的 LLM 调用仍会记录。
- **暂停与卸载**：菜单栏可随时「暂停观测」。卸载前请先在「运行设置」关闭 **Node 兼容** 与 **系统根证书信任**（并清理自行写入 shell 的环境变量），退出后移除应用与系统扩展；确认不再需要历史数据后再删除 `~/.llm-inspector/`。

---

## 从源码构建

需准备 Rust、Node.js / npm 与 Xcode 工具链。构建脚本默认启用 Cargo 离线模式，首次构建前先拉取依赖：

```bash
npm --prefix ui ci
cargo fetch && cargo fetch --manifest-path ui/src-tauri/Cargo.toml
cargo test -p llm-inspector-llm-protocol -p llm-inspector-dialect-js -p llm-inspector-runtime-config
npm --prefix ui run build
bash macos-app/build.sh
```

默认产出 ad-hoc 签名包；分发签名与公证可通过 `SIGN_IDENTITY`、`LIS_PROFILES_DIR` 配置（见 [macos-app/build.sh](./macos-app/build.sh)）。更多设计细节见 [模块地图](./docs/01-architecture-modules.md) · [观测与存储管线](./docs/02-observation-pipeline.md) · [代理链路](./docs/06-proxy-chain-capture-insertion.md)。欢迎通过 [dialects/](./dialects/) 贡献新方言或提交最小复现 Issue（请勿附带真实凭证与会话流量）。
