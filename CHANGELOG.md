# 更新日志

[返回首页](./README.zh-CN.md) · [English](./CHANGELOG.en.md) · [Gitee 发行说明](https://gitee.com/tlaic/llm-inspector/releases) · [GitHub Releases](https://github.com/caihuaqian/llm-inspector/releases)

## 0.33.2

### 新增与优化

- **双轮全量上下文序列对齐对比与块内高亮 Diff（`#analytics` / `L2`）**：
  - 新增 `GET /api/analytics/call-sequence/<id>` 物化单轮从 `#0` 到末尾的完整请求块序列（`request_blocks`）与响应块（`response_blocks`）语义摘要（自动折叠多模态巨型 Base64），并支持 `GET /api/analytics/cache-diff/<id>?against=<left_id>` 精确对齐已选左轮并生成围绕首处差异字符的预览；
  - 双轮并排对比视图基于确定性 `content_id` LCS 还原全序列块级变更、移除、新增与下标位移（一键切换「从差异起（折叠一致块） / 从头完整展开 (#0→末) / 仅看差异 + 本轮输出」），彻底消除存储增量 `delta` 与快照根混比导致的错位；
  - 新增块内逐行与行内字符级红/绿高亮对比面板（长一致行自动折叠、支持切换完整块全文），针对 `tl_` 工具定义突变自动提取工具增删改与重排清单摘要。
- **耗时拆解卡片去黑话与协议不变量拆分**：
  - 将生硬的「三段式墙钟与工具间隙」重命名为直观的「耗时拆解（模型 / 工具 / 闲置）」，主指标聚焦 **有效执行时长**（模型活跃时长 + 本地工具耗时）；
  - 基于协议不变量（前轮 `stop_reason` 工具调用状态与下轮 `has_user_turn`）零魔法阈值拆分 **本地工具** 与 **提问闲置**，避免跨天/长停顿会话将人工闲置误算为本地工具空档。
- **前端子路径静态挂载与动态 API 基址支持**：Vite 构建启用 `base: './'` 纯相对资源路径，并支持通过 `window.__LIS_API_BASE__` 注入自定义同源代理或独立后端基址。

## 0.33.1

### 新增

- **本机智能体只读查询与会话分析 Skill（`skills/llm-inspector/`）**：
  - 提供零外部依赖的 Node.js 22+ CLI 与可导入 ESM 库（`scripts/lis-query.mjs` + `lis-query.d.ts`），无需 `npm install` 即可跨平台运行并支持软链挂载至各类智能体技能目录；
  - 使用 `node:http` 直连 `127.0.0.1:8642`（自动绕过环境变量 `HTTP_PROXY` 并携带合法 `Host` 头），当 `:8642` 未启动时自动通过内置 `node:sqlite`（`readOnly: true`）离线只读降级；
  - 覆盖 `status`、`sessions`、`session <id>`（无进程耦合还原主会话、`↳` 子会话、`⚙️` 旁路、`⑂` 分叉与 `🗜️` 压缩时间线）、`anatomy <id | from..to>`（单轮全量前缀物化配对工具源文件路径与区间 6 类字节解剖）、`cache-diff <id>`、`calls`、`call <id> [--chain]`、`blob <cid>` 与 `stats`，默认自动折叠多模态 `inlineData` 巨型 Base64 防止撑爆调用方上下文。

## 0.33.0

### 新增

- **会话拓扑与选段分析工作台（`#analytics`）**：
  - 全宽三段式分析布局：顶部统一筛选框（`日 / 周 / 月 / 年` 日期联动与 `#ID` 区间直取、进程与模型多选、全文提问/标签检索、排序与特征快筛胶囊）、常驻紧凑会话列表，以及整页滚动时固定在视口顶部的「当前锚定」会话条；
  - `#calls` 调用列表支持复选与 `Shift+Click` 区间连选，一键「带入选段分析 ➔」直达 `#analytics`；
  - 上下文水位爬坡与缓存命中率双轴图（支持鼠标横向拖拽框选任意子区间、自动翻转防遮挡悬浮提示、`Epoch` 与用户提问 `Q1..Qn` 快捷胶囊）、五联核心指标卡、固定选段 A/B 对比、上下文压缩（Compacting）经济性核算与一键复制 Markdown 选段报告；
  - 选段轮次与提问时间线明细表（支持一键筛选 `缓存从 0% / 骤降`、`用户提问轮`、`⑂ 分叉 / /btw`、`⚙️ 旁路`、`压缩边界`）及内联单轮/双轮并排问答与前驱块 Diff 检视器；
  - 会话置顶（Pin）、自定义名称与多标签本地持久化（`~/.llm-inspector/session-annotations.json`），支持「近问 / 首问」自动命名切换与短杂项折叠。
- **无进程耦合（PID-Blind）确定性会话与父子拓扑还原引擎**：
  - 摒弃 `PID + 时间窗` 启发式猜测，完全基于协议与内容不变量：前缀哈希链（自动剥离框架固定引导块、冲突 `session_ref` 一票否决、首条人类提问 `first_ur_id` 抗动态 `sy_` 刷新续链）与显式 `session_ref`；
  - 定长 24 字符唯一非路径输出锚点精确关联（`FNV-1a` 索引，严格区分响应产出表与历史引用表），自动还原跨断链 Compacting 连续世代（`Epoch 1..N`）、跨轮/跨进程 `↳ 子会话（Subagent）` 父子树（支持一键切换与 `∑` 整树总账汇总）及 `⚙️ 旁路` 小调用；
  - 多世代主干回溯保留全部历史爬坡世代，仅将 `≤2` 轮死胡同短枝剥离为 `⑂ /btw` 或重试分叉。
- **只读分析索引、Blob 6 类体积解剖与缓存骤降根因定位（`L2`）**：
  - 新增幂等二级索引与 `/api/analytics/nodes`、`/api/analytics/facets`、`/api/analytics/slice-anatomy`（按 `sy_/tl_/ur_/tc_/tr_/th_/rw_` 统计新增与继承前缀字节构成及 Top 巨型块预览）、`/api/analytics/cache-diff/<id>`（定位缓存归零首变块、5 分钟 TTL 过期或模型切换）及 `/api/content-blob/<cid>`。
- **流式首字 / 思考耗时 / 吐字速率与连接健康度观测（`L3`）**：
  - SQLite `calls` 表幂等扩列（`ttft_ms`、`first_output_ms`、`abort_source`、`conn_reused`、`connect_ms`、`wire_req_bytes`、`wire_resp_bytes`），存量历史库启动自动无损升级；
  - 转发侧 `O(1)` 记录分块时间偏移并在结案时还原首字延迟（TTFT）、思考耗时与正文吐字 TPS（覆盖四大内置协议及 v4 方言），支持区分 `client_abort` / `upstream_error` / `timeout` 并在详情抽屉展示 L3 指标条。

### 修复

- **Windows 捕获端编译修复**：修复 `crates/capture-windows` 在 `tokio::select!` 前的 `inc.dst` 借用冲突。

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
