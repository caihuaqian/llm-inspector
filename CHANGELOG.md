# 更新日志

[返回首页](./README.zh-CN.md) · [English](./CHANGELOG.en.md) · [Gitee 发行说明](https://gitee.com/tlaic/llm-inspector/releases) · [GitHub Releases](https://github.com/caihuaqian/llm-inspector/releases)

## 0.32.0

### 新增

- **二进制 Connect / Protobuf 双向流方言宿主支持**：
  - 针对二进制 `Content-Type`（`connect+proto`、`connect+json`、`proto`/`protobuf`/`x-protobuf`、`grpc*`、`octet-stream`）独立判别请求与响应方向并走 Latin-1 字节保真透传给 JS 方言；
  - 新增 HTTP 上行增量事件 `RequestChunk`（含 `fin` 半关信号）及可选 JS 回调 `onRequestChunk({ ts, flowId, reqSeq, chunk, fin })`，并在 `ResponseStart` 时预热请求增量解码器以兼容 HTTP 层 gzip 双向流；
  - 全链路透传 `reqSeq`（`onRequest` / `onResponseChunk`）并新增可选回调 `onRequestComplete({ ts, flowId, reqSeq, flowEnd })`，支持无 query 会话参数的 HTTP/2 多路复用 RPC；
  - QuickJS 宿主注入 `Lis.zstd()` 载荷层解压（Latin-1 往返 + 32 MiB 防炸弹上限），配套 `connect_binary_replay` 集成测试。
- **跨平台捕获侧自适应 `FdBudget` 与 SYN 门控取消联动**：启动统一抬升 `RLIMIT_NOFILE`，按地址族（IPv4/IPv6）隔离建连期槽位；macOS 建连期延迟分配 `socketpair`；Linux 改为并发 `preconnect` 根治队头阻塞；Linux/Windows 在客户端门控期放弃（`RST`/`FIN`/`SocketClose`）时立即中止上游 `preconnect` 并释放配额。
- **四大标准协议支持非 SSE JSON 响应**：Anthropic、OpenAI Chat、OpenAI Responses、Gemini 均补齐非流式 JSON 响应解析。
- **开发脚本增强**：`scripts/lis-up.sh` 新增 `--detach` 模式，交由 macOS `launchd` 独立托管。

### 修复

- **`FULL` 模式下补落方言流最终快照**：修复 `full_mode_snapshot` 与 `finish` 提前返回互相跳过导致方言流缺少完整 `samples/` 最终快照的问题。
- **Gemini 封装元数据清洗**：从 `request` 外壳元数据中剥离内层请求体，避免冗余落库。

## 0.31.0

### 新增

- **Windows 10/11 (x64) 原生支持**：基于 WinDivert 2.2.2 + `smoltcp` 用户态重组栈实现按进程透明捕获（兼容 Win11 HVCI 内存完整性保护），提供 NSIS 图形安装向导（`setup.exe`）与免安装绿色包（`portable.zip`）打包脚本（`windows-app/`）。
- **Windows `+agy` 快捷预设支持桌面端**：在运行设置点击 `+agy` 时自动补齐 `agy` CLI 与 Antigravity 桌面端（限定安装目录路径正则，避免误匹配其他应用的 `language_server.exe`），跳过已有或已排除规则（PR #1）。
- **统一 `#calls` 与 `#stats` 顶栏与“本周”统计口径**：调用记录与用量统计页面共用一致的时间范围筛选与汇总卡片，新增“本周”维度。
- **方言插件开发文档与中立教学模板**：主仓移除特定商业网站方言，仅保留中立的 `dialects/example-sse` 模板，并补充 `docs/dialects/` 全套中文开发指南（路由配置、JS 回调、`emit` 字段与离线回放测试）。

### 修复

- **修复 TCP 发送缓冲区满时的数据乱序**：`crates/tcp-reassembly` 引入 `send_offset` 并仅推进队列头部，在同一把锁下维护积压字节计数，根治 64 KiB 写满时后续数据块倒序插入导致客户端黑屏或断流的问题，并补齐回归测试（PR #1）。
- **macOS 透明代理隧道看门狗**：增强异常状态检测与恢复稳定性。

## 0.30.8

### 新增

- **中英双语界面（i18n）**：前端全量接入 `i18next`，覆盖调用记录、详情抽屉、用量统计、流观测和运行设置全部页面；侧栏左下角可即时切换 `中文 / EN`，自动持久化语言偏好并联动组件库与日期格式。
- **中英双语文档与对比说明**：精简仓库首页结构，补充英文版 `README.md`、`CHANGELOG.en.md` 与双语架构示意图，并在首页提供与常见观测路线的对比说明。

## 0.30.7

### 升级提醒

**ChatGPT Web 和 Gemini Web 解析器从主程序拆分为独立插件。** 从 0.30.6 升级后，请在「运行设置 → 方言插件」检查对应插件是否已安装并启用。缺少时请[导入网页方言包](./README.zh-CN.md#网页对话与方言插件)。只使用标准 LLM API 的用户无需安装插件。

### 新增

- 可在运行设置中导入、查看源码、启停、升级和卸载方言插件。升级同名插件时保留自定义域名和启停状态。
- 新增「根证书与运行时信任」设置，可查看本地 CA 指纹、管理登录钥匙串信任，并按需为 Node / Electron 桌面应用开启证书兼容。首次开启后需重开目标应用。

### 修复

- 修复部分网页请求被误识别为 OpenAI Chat Completions、导致调用记录一直显示 Pending 的问题。
- 改进 Anthropic 多轮对话关联。缓存断点 `cache_control` 在轮次间移动时，相同内容仍可复用，减少工具调用历史意外断开的情况。

## 0.30.6 · 首个公开发行版

- 提供 macOS 12 及以上的 Apple Silicon 和 Intel 安装包。可按程序名、路径或 PID 选择观测目标。
- 支持 Anthropic Messages、OpenAI Responses、OpenAI Chat Completions 和 Gemini，内置 ChatGPT Web、Gemini Web 解析器。
- 支持查看多轮上下文、工具调用、流式回复和活跃连接。按时间、模型或协议统计调用次数、Token 用量和缓存命中率。
