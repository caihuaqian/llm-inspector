![LLM Inspector · 操作系统级透明 LLM 观测器](./docs/images/readme-banner.png)

**看清 Agent 把什么发给了模型，调用了哪些工具，Token 又花在了哪里。**

LLM Inspector（LIS）把命令行智能体、IDE 和浏览器里的模型调用放进同一份本地记录。选中要观察的进程，就能从一次请求读到模型回复，沿着上下文查看工具调用和结果。无需修改应用的 Base URL、配置应用代理、接入 SDK 或安装浏览器扩展。

[下载 macOS 版](https://gitee.com/tlaic/llm-inspector/releases) · [更新日志](./CHANGELOG.md) · [记录第一次调用](#记录第一次调用) · [接入网页对话](#接入网页对话) · [工作原理](#工作原理) · [从源码构建](#从源码构建)

## 一次提问背后发生了什么？

假设你让编程助手「找出失败的测试并修好它」。界面上只看到一句提问和一段总结，中间可能发生了多次模型调用。

| 想知道什么 | 在 LLM Inspector 里怎么看 |
| --- | --- |
| 模型看到了哪些代码和指令？ | 打开 **调用记录 → 内容**，按类型筛选 System、用户消息、工具定义和工具结果，在已加载的上下文里搜索文件名。 |
| 哪一步让 Agent 改变了做法？ | 展开上文，对照模型发出的工具调用、下一次请求带回的测试输出和最终回答。 |
| 为什么这一小时输入量突然变大？ | 在 **用量统计** 里按模型或协议查看趋势，从汇总打开对应的调用记录，比较输入、输出和缓存读取量。 |
| 浏览器里的对话也能一起看吗？ | 导入对应的[方言插件](#接入网页对话)，新产生的网页对话就能与标准 API 调用一起查看。 |

LIS 能看到的是应用与模型服务之间传输的内容。只在本地执行、没有发回模型的命令输出，不会出现在调用记录里。

## 平台支持

| 平台 | 目前进度 |
| --- | --- |
| [macOS](./docs/03-runtime-macos.md) | **当前发行平台**。macOS 12 及以上，支持 Apple Silicon 和 Intel。 |
| [Linux](./docs/04-runtime-linux.md) | 实验阶段。已有 ARM64 上的 eBPF 捕获实现，面向开发者验证。 |
| [Windows](./docs/05-runtime-windows.md) | 规划中，尚无可用安装包。 |

## 记录第一次调用

以下步骤适用于 macOS，界面名称以仓库中的 0.30.7 版为准。建议先选一个命令行工具，用不含敏感信息的问题试跑。

1. **安装应用。** 从 [Gitee Releases](https://gitee.com/tlaic/llm-inspector/releases) 下载对应的 DMG。Apple Silicon 选 `arm64`，Intel 选 `x86_64`。将 `LLM-Inspector.app` 拖入 `/Applications`，再从应用程序目录打开。
2. **允许系统接管连接。** 按 macOS 提示批准 LLM Inspector 的网络扩展和 VPN 配置。这里用的是本机透明代理，目标应用仍使用原来的服务地址。
3. **授权查看 HTTPS 内容。** 在 **运行设置 → 根证书与运行时信任** 中开启「系统根证书（登录钥匙串）」。此操作会改变当前用户的证书信任设置，请先了解[记录范围与隐私](#记录范围与隐私)。
4. **选择监听目标。** 在 **运行设置 → 监听目标** 中添加实际发起请求的程序名（如 `codex`），点击「保存并应用」。也可按路径正则或 PID 选择。空列表不接管任何新连接。
5. **验证结果。** 让目标应用新建连接，发送一句「只回复 OK」。打开 **调用记录 → LLM 调用**，点开新记录，核对进程、模型、请求内容和回复。

监听规则可以在线调整，无需重启 LIS。已建立的直连不会中途转入观测。如果应用一直复用旧连接，可重开目标应用再试。

部分 Node / Electron 应用使用独立的证书信任设置。需要时开启「Node / Electron 桌面应用兼容」，再重开目标应用。终端里的 Node 工具可按同一卡片提示设置 `NODE_EXTRA_CA_CERTS`。

## 接入网页对话

**标准 API 开箱可用。网页版 ChatGPT 和 Gemini 使用各自的通信格式，从 0.30.7 起需要单独导入解析插件。** 项目把这类解析器叫作「方言」。

![方言包由 manifest.json 和 index.js 组成，可在运行时加载](./docs/images/dialect-plugin.png)

1. 准备可信来源的 `web-chatgpt-*.zip` 或 `web-gemini-*.zip`。也可以用下方命令从[仓库示例](./dialects/)打包。
2. 在 **运行设置 → 方言插件（Dialects）** 中点击「导入方言包（.zip）」，确认插件启用、匹配域名和路径正确。
3. 将浏览器实际负责联网的进程加入监听目标并保存。打开网页发起一轮新对话，在 **调用记录** 中查看结果。

在仓库根目录运行以下命令即可生成两个示例包，需要 Python 3。

```bash
bash scripts/pack-dialects.sh
# 输出到 dist/dialects/
```

插件包中的 `manifest.json` 描述匹配规则，`index.js` 负责解析。可以在界面中查看源码、调整域名和路径、启停或升级插件。网页接口变化时，插件可能需要更新。

## 工作原理

![以 macOS 为例，从应用进程经 NetworkExtension 到本地 Rust 引擎和存储](./docs/images/how-it-works.png)

- **按进程选择连接。** macOS 的 NetworkExtension 负责匹配和转交流量，普通用户权限下的桌面应用运行 Rust 观测引擎。无需向目标进程注入代码。
- **边转发边解析。** 对允许解密的连接，LIS 在本机终止 TLS 并与上游建立连接。支持 HTTP/1.1、HTTP/2、SSE 和 WebSocket，也能处理 HTTP CONNECT 和 SOCKS5 链路。
- **把协议还原成调用。** 内置 Anthropic Messages、OpenAI Responses（含 WebSocket）、OpenAI Chat Completions 和 Gemini 解析器。自定义协议可交给方言插件。
- **复用重复内容。** 多轮请求可能反复携带同一段历史。LIS 复用已存储的内容，打开详情时再展开上文。根据历史前缀推断的关联可能在上下文压缩或改写后断开。

输入用量包含新读和缓存读取，缓存命中率按缓存读取占输入总量的比例计算。部分网页接口没有返回 Token 数，此时显示的 0 不能用来判断实际消耗。

## 没看到预期的调用？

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
