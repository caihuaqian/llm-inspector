# LLM Inspector

[English](./README.md) · **简体中文**　|　[下载 macOS 版](#记录第一次调用) · [Gitee 发行列表](https://gitee.com/tlaic/llm-inspector/releases) · [更新日志](./CHANGELOG.md) · [隐私与撤销授权](#记录范围与隐私)

**在操作系统层按进程透明捕获 LLM API 调用。**

选中 Claude Code、Codex 或 IDE 中实际发起请求的进程，就能在 LLM Inspector（LIS）里查看发给模型的提示词、工具调用和回传结果。无需修改应用的 Base URL、配置应用代理或接入 SDK。

**遇到自定义协议？给 LIS 加载一个 JavaScript 方言包。** LIS 内置常用 LLM API 解析器，也能通过插件支持更多通信格式。例如，加载 [ChatGPT 和 Gemini 网页方言](#接入网页对话)后，就能在同一份调用列表里回看新产生的网页对话，无需安装浏览器扩展。

![LLM Inspector · 操作系统级透明 LLM 观测器](./docs/images/readme-banner.png)

**每次调用都留记录，重复的上下文只存一份。** 即使智能体每轮都重发完整历史，LIS 也能复用已保存的消息、系统提示词和工具定义。匹配到历史前缀时，连内容 ID 列表也只需[增量保存](#长会话如何节省存储空间)。

首次使用时，请按 macOS 提示批准网络扩展和本机 VPN 配置。查看 HTTPS 明文还需让目标应用信任本地根证书。新的监听规则从新建连接开始生效。

[记录第一次调用](#记录第一次调用) · [自定义协议与方言插件](#自定义协议与方言插件) · [工作原理](#工作原理) · [同类工具对比](#同类工具对比) · [排查问题](#排查问题) · [从源码构建](#从源码构建)

## 你想看什么？

![调用记录中同时显示 Codex、Claude Code、ChatGPT 网页版和 Gemini 网页版](./docs/images/overview.png)

*开发版界面截图，使用示例数据。网页示例已启用方言插件，每一行都是独立的调用记录。*

| 从哪里开始 | 在 LIS 里怎么看 |
| --- | --- |
| [Claude Code、Codex 或 IDE](#记录第一次调用) | 在「调用记录」打开详情，按系统指令、用户消息、工具定义或工具结果筛选，也可以在已加载的上下文中搜索文件名。 |
| [ChatGPT 或 Gemini 网页对话](#接入网页对话) | 新开一段对话，再追问一次，查看两轮问答是否都能回看。 |
| 某个时段的 Token 用量突然上升 | 在「用量统计」按模型或协议查看趋势，打开高峰时段的调用，对比输入、输出和缓存读取量。 |

<details>
<summary>展开示例 #36 · 购物车的免邮测试为什么失败了？</summary>

编程助手执行了 <code>cargo test --test cart</code>。下一次请求里，工具结果显示预期运费为 0，实际收取了 5 元。搜索 <code>cart.rs</code>，就能核对模型收到了哪条报错。

![调用详情示例，展示测试命令、失败断言和模型解释](./docs/images/calls.png)

</details>

LIS 只能看到客户端和服务之间实际传输的内容。本地没有回传的命令输出、服务端额外添加的上下文都无法显示。部分网页接口不返回 Token 数，显示 0 或横线时，用量可能未知。

## 平台支持

| 平台 | 目前进度 |
| --- | --- |
| [macOS](./docs/03-runtime-macos.md) | **当前发行平台**。macOS 12 及以上，支持 Apple Silicon 和 Intel。 |
| [Linux](./docs/04-runtime-linux.md) | 实验阶段。已有 ARM64 上的 eBPF 捕获实现，面向开发者验证。 |
| [Windows](./docs/05-runtime-windows.md) | 规划中，尚无可用安装包。 |

## 记录第一次调用

**先选对文件。** 在 [Gitee 发行列表](https://gitee.com/tlaic/llm-inspector/releases) 找到对应版本的 DMG。使用 0.30.7 观测标准 API 只需安装 DMG，查看网页对话还需对应的[方言 ZIP](#接入网页对话)。仓库源码 ZIP 不能用来安装应用或导入插件。

如果发行页只有源码包，可以下载下面的上一版，或[从源码构建](#从源码构建)。

**上一版 0.30.6** · [Apple Silicon](https://gitee.com/tlaic/llm-inspector/releases/download/0.30.6/LLM-Inspector-0.30.6-macos-arm64.dmg) · [Intel](https://gitee.com/tlaic/llm-inspector/releases/download/0.30.6/LLM-Inspector-0.30.6-macos-x86_64.dmg) · [SHA256SUMS](https://gitee.com/tlaic/llm-inspector/releases/download/0.30.6/SHA256SUMS)。该版内置网页解析器，尚无下文的证书和方言管理卡片。请按[该版发行说明](https://gitee.com/tlaic/llm-inspector/releases#release-0.30.6)安装。

### macOS 版 0.30.7 首次使用

建议先选一个命令行工具，用不含敏感信息的问题试跑。

1. **安装应用。** 下载 DMG 后核对对应版本的 SHA-256 校验值。Apple Silicon 选 `arm64`，Intel 选 `x86_64`。将 `LLM-Inspector.app` 拖入 `/Applications`，再从应用程序目录打开。
2. **允许系统接管连接。** 按 macOS 提示批准 LLM Inspector 的网络扩展和 VPN 配置。这里用的是本机透明代理，目标应用仍使用原来的服务地址。
3. **授权查看 HTTPS 内容。** 在 **运行设置 → 根证书与运行时信任** 中开启「系统根证书（登录钥匙串）」。此操作会改变当前用户的证书信任设置，请先了解[记录范围与隐私](#记录范围与隐私)。
4. **选择监听目标。** 在 **运行设置 → 监听目标** 中添加实际发起请求的程序名（如 `codex`），点击「保存并应用」。也可按路径正则或 PID 选择。空列表不接管任何新连接。
5. **验证结果。** 让目标应用新建连接，发送一句「只回复 OK」。打开 **调用记录 → LLM 调用**，点开新记录，核对进程、模型、请求内容和回复。

监听规则可以在线调整，无需重启 LIS。已建立的直连不会中途转入观测。如果应用一直复用旧连接，可重开目标应用再试。

部分 Node / Electron 应用使用独立的证书信任设置。需要时开启「Node / Electron 桌面应用兼容」，再重开目标应用。终端里的 Node 工具可按同一卡片提示设置 `NODE_EXTRA_CA_CERTS`。

## 自定义协议与方言插件

有些 AI 服务使用自己的请求格式和流式响应格式。LIS 把解析这些格式的 JavaScript 插件称为「方言」。只要能捕获并解密对应流量，就可以编写方言，把请求和响应还原成调用记录与多轮对话。新增或更新解析器无需重新编译 LIS。

![方言包由 manifest.json 和 index.js 组成，可在运行时加载](./docs/images/dialect-plugin.png)

方言包里的 `manifest.json` 指定要匹配的域名、路径和请求方法，`index.js` 负责解析消息。在「运行设置 → 方言插件」中，可以查看源码、调整匹配规则，单独启停或升级每个插件。

### 接入网页对话

ChatGPT 和 Gemini 网页版各自使用不同的通信格式。从 0.30.7 起，对应的方言包需要单独导入 **LIS**。

1. 准备可信来源的 `web-chatgpt-*.zip` 或 `web-gemini-*.zip`。也可以用下方命令从[仓库示例](./dialects/)打包。
2. 在 **运行设置 → 方言插件（Dialects）** 中点击「导入方言包（.zip）」，确认插件启用、匹配域名和路径正确。
3. 将浏览器实际负责联网的进程加入监听目标并保存。新开一段对话，再追问一次，在 **调用记录** 中核对两轮问答。LIS 不会批量导入以往的网页聊天。

在仓库根目录运行以下命令即可生成两个示例包，需要 Python 3。

```bash
bash scripts/pack-dialects.sh
# 输出到 dist/dialects/
```

网页方言还原的是浏览器与网站之间的问答。网站后端如何拼接提示词、如何调用内部模型，LIS 无法从浏览器流量中看到。网站接口变化时，方言可能需要更新。

## 工作原理

![以 macOS 为例，从应用进程经 NetworkExtension 到本地 Rust 引擎和存储](./docs/images/how-it-works.png)

- **按进程选择连接。** macOS 的 NetworkExtension 负责匹配和转交流量，普通用户权限下的桌面应用运行 Rust 观测引擎。无需向目标进程注入代码。
- **边转发边解析。** 对允许解密的连接，LIS 在本机终止 TLS 并与上游建立连接。支持 HTTP/1.1、HTTP/2、SSE 和 WebSocket，也能处理 HTTP CONNECT 和 SOCKS5 链路。
- **把协议还原成调用。** 内置 Anthropic Messages、OpenAI Responses（含 WebSocket）、OpenAI Chat Completions 和 Gemini 解析器。自定义协议可交给方言插件。

输入用量包含新读和缓存读取，缓存命中率按缓存读取占输入总量的比例计算。

### 长会话如何节省存储空间

假设一次请求带了 100 条历史消息，下一次请求原样带回这 100 条，又追加了两条。LIS 会保留两次调用各自的时间、模型和用量，同时在两处减少重复写入。

| 存储对象 | 第二次请求怎么存 |
| --- | --- |
| **消息正文（Blob 去重）** | 用内容类型和归一化后的内容哈希生成 ID。已有的 100 条消息直接复用，新增的两条也只在本地没有相同内容时才写入。 |
| **内容 ID 列表（Delta 增量存储）** | 命中这 100 条消息的共同前缀后，记录对已有历史的引用，`delta` 里只写后两个 ID。前缀索引也只补写新增部分。 |

打开调用详情时，LIS 沿引用还原上文。即使上下文被压缩或改写，无法匹配历史前缀，内容相同、类型相同的 Blob 仍能复用。

这项优化节省的是本地磁盘空间和写入量，不会改变应用发出的请求或模型服务的 Token 计费。

## 排查问题

| 现象 | 先检查 |
| --- | --- |
| 「流观测」没有目标进程 | 确认菜单栏未暂停观测、扩展已获批准、规则匹配实际联网进程。程序名需完全匹配，浏览器可能由子进程发请求。 |
| 有连接，没有明文内容 | 检查目标运行时是否信任本地根证书，以及域名是否命中「TLS 免解密绕过」或证书拒签自动熔断。 |
| 有请求，没有结构化对话 | 在「未识别 LLM」中查找疑似调用，核对协议路由和方言版本。其他流量的样本可在「Unknown」中查看，具体取决于记录设置。 |

## 记录范围与隐私

**只观测你有权检查的进程。** 根证书信任的影响范围比监听列表更广。选择浏览器还可能接触同一进程访问其他站点的流量。

- 目标应用照常与原服务通信。LIS 默认把观测记录、配置和本地 CA 存在 `~/.llm-inspector/`，包括 `traces.sqlite` 和 `blobs/`。请保护整个目录，尤其是 CA 私钥。
- 本机记录可能包含源码、提示词、认证头和 Cookie。CLI 的 `export --redact` 可对部分认证头脱敏，分享前仍需检查正文和附件。
- 「未识别流量记录」可选 `NONE`、按类别逐月采样的 `SAMPLE` 或开发录制 `FULL`。**NONE 只关闭未识别流量记录**，已识别的 LLM 调用仍会保存。临时排查时可将 FULL 限定到指定主机。

### 暂停与撤销授权

临时停止时，从菜单栏选择「暂停观测」。不再使用时，先在运行设置关闭由 LIS 管理的 Node 兼容和系统根证书信任，移除自己添加的终端环境变量，再退出应用。按 macOS 提示移除应用及其网络扩展。卸载应用后如需清空历史，请先确认不再需要数据，再单独清理上述目录。

## 同类工具对比

| 能力 | **LLM Inspector** | [AgentSight](https://github.com/eunomia-bpf/agentsight/blob/master/docs/agents.md) | [claude-tap](https://github.com/liaohch3/claude-tap/blob/main/docs/support-matrix.md) | [ccglass](https://github.com/jianshuo/ccglass) | [Tacket](https://github.com/maddiedreese/tacket) |
| --- | --- | --- | --- | --- | --- |
| **系统级透明观测** | **macOS 按进程捕获** | Linux eBPF | — | — | — |
| **要改应用代理或 Base URL 吗？** | **无需修改** | eBPF 无需修改 | 启动器按需设置代理或端点 | CLI 自动设置，部分 IDE 需手动配置 | 无需修改，网页需装扩展 |
| **标准 LLM API 分析** | Messages、Responses、Chat Completions、Gemini | [请求、响应与用量](https://github.com/eunomia-bpf/agentsight) | 请求、上下文差异、缓存 | 请求、缓存、费用 | — |
| **自研 CLI Agent 能接入吗？** | **按进程选择，无需专用启动器** | 取决于 TLS 运行库 | 需核对客户端和代理模式 | 通用启动命令，需支持端点环境变量 | — |
| **Electron 客户端分析** | 按联网进程捕获，可能需额外信任证书 | 部分 IDE 可读会话文件 | Codex App 指定接口可抓取，Cursor 可读会话文件 | CodeBuddy IDE 可通过代理接入 | 可读部分桌面会话文件 |
| **网页 AI 多轮对话整理** | ChatGPT、Gemini，插件装在 LIS 内 | 可采集浏览器流量，对话还原未确认 | — | — | ChatGPT、Claude、Gemini，点击 Chrome 扩展保存 |
| **可独立加载 JS 方言包** | **[支持导入和热更新](#自定义协议与方言插件)** | — | — | — | — |

**如何判断自己的客户端能否接入？** 以一个写死 API 地址的自研 CLI 为例，LIS 可以直接按进程选择它。要看到 HTTPS 请求正文，还需客户端信任本地根证书。要还原成结构化调用，还需匹配内置协议或已有方言。部分 Electron 应用需要开启 Node 证书兼容并重启。

表头链接指向各项目的公开文档。表中「—」表示文档中未确认对应能力。各项未做同环境实测。读取会话文件可以回看消息，不能据此确认实际发出的 API 请求。

## 从源码构建

准备 Rust、Node.js 和 npm。构建 macOS 应用还需要 Xcode 工具链。构建脚本使用 Cargo 离线模式，首次构建前需为两个工作区下载依赖。

```bash
npm --prefix ui ci
cargo fetch
cargo fetch --manifest-path ui/src-tauri/Cargo.toml
cargo test -p llm-inspector-llm-protocol -p llm-inspector-dialect-js -p llm-inspector-runtime-config
npm --prefix ui run build
bash macos-app/build.sh
```

默认构建使用 ad-hoc 签名。实际加载系统扩展还取决于签名和授权配置，分发构建可通过 `SIGN_IDENTITY` 和 `LIS_PROFILES_DIR` 指定签名身份和描述文件，详见[构建脚本](./macos-app/build.sh)。

进一步阅读 · [模块地图](./docs/01-architecture-modules.md) · [观测与存储管线](./docs/02-observation-pipeline.md) · [代理链路](./docs/06-proxy-chain-capture-insertion.md)

## 参与贡献

想支持新站点，可以从[方言示例](./dialects/)开始。反馈兼容性问题时，请附上应用版本、系统版本、协议、复现步骤和预期结果。尽量用虚构的最小示例复现，避免在公开问题中上传真实会话、凭证或原始流量。
