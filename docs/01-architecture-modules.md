# 01 · 模块总览：分层架构、协议边界与实现状态（2026-12-17 代码核实版）

> 源码模块为粒度。状态图例：✅ 已实现并验收 · 🚧 部分实现/有缺口 · ❌ 未实现/不拦截。
> 专题展开：[02-公共观测管线](02-observation-pipeline.md) · [03-macOS](03-runtime-macos.md) · [04-Linux](04-runtime-linux.md) · [05-Windows](05-runtime-windows.md) · [06-代理链拓扑](06-proxy-chain-capture-insertion.md)。

## 一、分层总图

```text
┌────────────────────────────── 用户（浏览器 / Tauri 壳）──────────────────────────────┐
│        http://<serve>:8642(默认)/18081(部署)  UI: #calls #flows #settings（SSE 推）   │
└──────────────▲───────────────────────────────────────────────────────────▲──────────┘
               │ REST + SSE 实时流                                  │ PUT 配置 / 读回执
┌──────────────┴───────────────────────────────────────────────────────┴──────────────┐
│ 读面与配置面（公共）  inspector-api · runtime-config · ui/dist(嵌入) · export        │
└──────────────▲──────────────────────────────────────────────────────────────────────┘
               │ 只读连接查 traces.sqlite(WAL) + blobs/ + samples/
┌──────────────┴──────────────────────────────────────────────────────────────────────┐
│ 观测管线（公共，详见 02-observation-pipeline.md；由 inspector-runtime 统一装配与热更管理）│
│                                                                                      │
│  ┌─ 旁路观测冷路径（异步 mpsc，绝不阻塞转发）─────────────────────────────────────┐  │
│  │  transport::observe（SpoolBody 大包溢写 + gzip/zstd/br 解压 + 四轨分流）       │  │
│  │   ├─ 标准四族：llm-protocol（路由裁决 + SseParser + 四累积器 + LIS-Call/1）    │  │
│  │   ├─ 网页方言：dialect-js（QuickJS v4 沙箱状态机，✅ 两段写已通）              │  │
│  │   ├─ 未识别 LLM / 未知流量：generic_calls 薄行 / 三档采样（静态资源跳过）      │  │
│  │   └─ trace-store（独立写线程 + 强制凭据脱敏 → traces.sqlite + blobs/ + jsonl） │  │
│  └────────────▲────────────────────────────────────────────────────▲──────────────┘  │
│               │ HttpObsEvent (Req/Resp Tee)                        │ WsFrame (🚧仅jsonl)
│  ┌────────────┴────────────────────────────────────────────────────┴──────────────┐  │
│  │ 1:1 转发热路径（每条客户端流独享一条上游连接，零全局池、零全量缓冲）           │  │
│  │  ① transport::entry（3B 首包分诊）：                                           │  │
│  │     HTTP CONNECT 代理腿 ✅ │ SOCKS5 代理腿 ✅ │ 直连 TLS 腿 ✅ │ 明文 H1 腿 ✅  │  │
│  │  ② tls-mitm：上游先行真实握手 → ALPN 1:1 镜像动态签证书（非 HTTP / mitm_bypass / 拒签熔断走盲隧道）│  │
│  │  ③ transport::forward / ws：HTTP/1.1 ✅ · HTTP/2 ✅ · SSE ✅ · WS 1:1 帧桥 ✅   │  │
│  └────────────▲───────────────────────────────────────────────────────────────────┘  │
└───────────────┼── CapturedConnection 契约（仅限出站 TCP；UDP / QUIC 原样放行不进管线）┘
                │
┌───────────────┴────────────────┐   ┌────────────────────────────────────────────────┐
│ 捕获·mac（NE 系统扩展）        │   │ 捕获·linux（root 用户态 + eBPF）                │
│  capture-macos(规则判定+延迟开)│   │  capture-linux(bpf/tunif/pump/consumer/         │
│  capture-ipc(UDS 逐流传递)     │   │   proc/proc_events/config)                     │
│  macos-app(Swift 壳/FlowPump)  │   │  tcp-reassembly(用户态 TCP 栈，SYN 门控延迟开)  │
└───────▲────────────────────────┘   └──────▲─────────────────────────────────────────┘
        │ NEAppProxyTCPFlow (UDP 直放)      │ TUN(lis0) + eBPF maps/RingBuf (仅 SOCK_STREAM)
┌───────┴────────────────────────┐   ┌──────┴─────────────────────────────────────────┐
│ 内核·mac：NetworkExtension     │   │ 内核·linux：cgroup/connect4/6 + sockops        │
│ (NETransparentProxyProvider)   │   │  + sched_process_{exec,exit} tracepoint        │
└────────────────────────────────┘   └────────────────────────────────────────────────┘
```

---

## 二、传输与协议支持速览（代码核实口径）

> 逐层握手时序与边界条件详见 [02-observation-pipeline.md](02-observation-pipeline.md)。

| 协议层 | 已支持（✅） | 部分支持 / 待收口（🚧） | 不拦截 / 不支持（❌） |
|---|---|---|---|
| **L3 / L4** | **TCP** over IPv4 / IPv6（含 `127.0.0.1`、`::1` 环回；双端均实现 TCP 延迟 open 保 Happy Eyeballs） | — | **UDP / QUIC / HTTP/3**（双端内核入口均直接原样放行非 TCP 流；挂 SOCKS5/HTTP 代理的浏览器自动退回 TCP H2 可测，**直连浏览器遇 `Alt-Svc: h3` 升级后会绕过观测**） |
| **代理与隧道** | 本机 **HTTP `CONNECT`** 代理腿（请求/应答 verbatim 中继）；本机 **SOCKS5 `CONNECT`** 无认证代理腿（支持域名/v4/v6） | — | SOCKS5 账密认证（`0x02`）与 `UDP ASSOCIATE`（`0x03`）；LIS 自身也不再提供显式代理监听端口 |
| **TLS / ALPN** | TLS 1.2 / 1.3 动态证书 MITM（上游先行握手，ALPN `h2` / `http/1.1` 1:1 镜像）；**非 HTTP ALPN、静态 `mitm-bypass.json` 规则、以及握手证书拒签自动熔断（123 号）均自动回放 `ClientHello` 转盲隧道** | — | 被绕过为盲隧道的连接不产出明文 HTTP 事件（保业务连通性 R05） |
| **L7 应用传输** | **HTTP/1.1**（keep-alive 多请求复用、明文 H1）、**HTTP/2**（多路并发 Stream、1MB 大头放宽）、**SSE**（零缓冲流式透传） | **WebSocket（H1 `101 Upgrade`）**：双侧 hijack 后只搬字节（109 号），Responses WebSocket 逐轮落库（100 号 C）✅；HTTP/2 边角见 94 号 | WebSocket over H2（RFC 8441）、明文 `h2c`、gRPC（`te: trailers` 当前剥离） |
| **编码与语义** | 请求/响应旁路解压 `gzip` / `zstd` / `br` / `deflate`（112 号，上层只看明文）；标准四族（**Anthropic Messages / OpenAI Responses(HTTP 与 WebSocket) / OpenAI Chat / Gemini**）+ `LIS-Call/1` 内容寻址前缀链去重；未识别 LLM 进 `generic_calls`；未知流量三档采样；URL 查 `routes.json` + 请求体形状裁决（107 号） | **QuickJS v4 网页方言**（如 `WebGemini`）：脚本纯解码、URL 规则在路由表、两段写落库（100 号、107 号）✅ | 多层叠加的内容编码（如 `gzip, br`）如实报不支持 |

---

## 三、模块清单（crate × 平台 × 状态）

### 公共（三平台共享）

| 模块 | 职责 | 状态 |
|---|---|---|
| `crates/capture-core` | `CapturedConnection` / `Destination` / `ProcessIdentity` / `CaptureBackend` 跨平台捕获契约 | ✅ |
| `crates/inspector-runtime` | 用户态观测总装运行时宿主——只做装配，不解析字节、不转换事件（独占锁、CA、52 号 `ObsGate` 观测闸、配置/插件热重载 watcher、1s 心跳与 `flow-status.json`）。macOS 桌面宿主与 `llm-inspector runtime` 都走它；Linux `llm-inspector capture` 暂在 `apps/inspector-cli/src/main.rs::run_capture` 里平行装配（所以 Linux 暂未写出 `flow-status.json`，也没有 `ObsGate`） | ✅ |
| `crates/tls-mitm` | CA 管理（`~/.llm-inspector/ca`）、手工 `ClientHello` record 缓冲与 SNI/ALPN 预解析、上游先行 TLS 握手、`rcgen`+`moka` 动态叶子证书签发 | ✅ |
| `crates/transport` | 唯一转发与观测底座（无监听端口）：`entry`（3B 四路分诊 + 代理 verbatim 握手 + 1:1 MITM/盲隧道）· `socks5`（SOCKS5 腿，101 号）· `upstream_conn`（Per-Flow 1:1 H1/H2 上游句柄）· `forward`（H1/H2 流式 `Tee`）· `ws`（升级后只搬字节，109 号）· `observe`（`SpoolBody` 溢写、解压、路由裁决、四轨分流、WS 会话、v4 方言调度）· `routing`（路由表装配与热重载，107 号） | ✅（H2 边角见 94 号） |
| `crates/llm-protocol` | 三层 Provider 识别（Host+Path / 标准路径 / 六键指纹+四家形状淘汰赛）、`SseParser`、四族流式累积器（Anthropic / OpenAI Responses / Chat Completions / Gemini）、`canonical`（`LIS-Call/1` 内容块哈希与前缀链计算） | ✅ |
| `crates/dialect-js` | JS 方言宿主：`dialects/*.js` 是纯解码器（只导出 `createAccumulator`），不声明 URL；只读文件扫描，按需起 QuickJS 引擎（32MB 内存上限、每条命令 200ms 预算、无 io/net）；v4 会话状态机引擎 | ✅ |
| `crates/trace-model` | 无依赖底层纯数据契约：`ObsEvent`、`HttpObsEvent`（含 `WsFrame`）、五家归一化 `Usage`、`Completeness` | ✅ |
| `crates/trace-store` | 独立 `trace-writer` 写线程 + 只读 WAL `Query`：`traces.sqlite`（`calls` / `chain_prefixes` / `generic_calls` / `unknown_samples`）+ 内容寻址 `blobs/` + `samples/`；强制凭据脱敏兜底 | ✅ |
| `crates/runtime-config` | `runtime-config.json` schema（监听规则、采样策略；系统扩展也读，只放进程过滤）、**`routes.json` 协议分流路由表**（107 号）与 **`mitm-bypass.json` TLS 免解密绕过表**（123 号：静态主机通配 + 自动熔断开关与回执）；跨平台规则编译与单引擎按序求值（89 号） | ✅ |
| `crates/inspector-api` | 本地回环只读 HTTP+SSE 服务与配置管理面（内嵌 `ui/dist` 静态资源；89 号平台规则模式校验） | ✅ |
| `crates/export` | JSON / JSONL 导出与脱敏 | ✅ |
| `apps/inspector-cli` | `serve` / `capture` / `ca` 子命令入口（按平台 `cfg` 接线 mac/linux 捕获后端） | ✅ |
| `ui/` | React + Ant Design 前端（`#calls` 增量链回溯 / `#flows` 活流监控 / `#settings` 规则与插件管理） | ✅（`#flows` 数据源当前仅 mac 写入 🚧） |
| `crates/tcp-reassembly` | 纯用户态 TCP 重组栈（SYN 门控延迟 open、4MB 写背压、v4/v6 RST） | ✅（平台无关，当前由 `capture-linux` 使用） |
| `crates/capture-spike` | 早期 Gate 0 原型验证脚手架 | ⏹ 历史遗留（不参与产品编译链路） |

### macOS 特定（详见 [03-runtime-macos.md](03-runtime-macos.md)）

| 模块 | 职责 | 状态 |
|---|---|---|
| `crates/capture-macos` | 系统扩展内轻量 Rust 静态库：`lis_should_claim` 规则判定（排除宿主/自身 PID）、`lis_flow_ready` 上游预连门控、逐流 IPC 递交 | ✅ |
| `crates/capture-ipc` | 系统扩展 ↔ 用户态宿主 `inspector-runtime` 的 Unix Domain Socket 帧协议（套接字文件名仍是 `agent-flow.sock`，兼容已安装的系统扩展）（控制握手 + 流 fd 透传，保背压与半关闭） | ✅ |
| `macos-app/`（Swift） | 菜单栏宿主 `llm-inspector-ui`（内嵌 `serve` + `inspector-runtime`）+ `TransparentProxyProvider`（仅接管 TCP，UDP 如实直放）+ `FlowPump` | ✅ |

### Linux 特定（详见 [04-runtime-linux.md](04-runtime-linux.md)）

| 模块 | 职责 | 状态 |
|---|---|---|
| `crates/capture-linux` | 用户态捕获主体：`bpf`（加载/挂载/四步时序）· `tunif`（`lis0` TUN / FAKE 路由 / sysctl）· `pump` · `consumer`（SYN 还原原目标 + `preconnect` 门控）· `proc` & `proc_events`（RingBuf 微秒级进程准入）· `config`（1s 热检 / 5s 对账） | ✅（87 号 P1 加固遗留 🚧：LRU map、netns 内核侧过滤、清理 `ipv6.rs`） |
| `crates/capture-linux/ebpf` | 内核态 eBPF 程序：`lis_connect4/6`（仅 `SOCK_STREAM` 改写 FAKE）、`lis_sock_ops`（端口映射发布）、`lis_sched_exec/exit`（进程生命周期推 `RingBuf`）、`SELF_TGIDS` 硬豁免 | ✅ |
| `crates/capture-linux-ebpf-common` | 内核态与用户态共享 `#![no_std]` 数据布局（`DstEntry`、`ProcEvent`、`FAKE_V4/V6`） | ✅ |

### Windows 特定（详见 [05-runtime-windows.md](05-runtime-windows.md)）

| 模块 | 职责 | 状态 |
|---|---|---|
| （尚无独立 crate） | 捕获原语规划中（候选：WFP ALE connect 重定向 / WinTUN + `tcp-reassembly`） | ❌（85 号 P2；API 与 UI `platform` 字段已预留） |

---

## 四、未实现与已知缺口汇总

1. **⚠️ 简写形态的用户消息归成 `rw_`**（100 号第九节顺带发现）：请求 `input[]` 里的消息不带 `"type":"message"` 时（官方 SDK 的简写形态），条目按原始 JSON 存、界面不按提问显示。改成 `ur_` 会让新旧链值对不上（类型前缀参与哈希），需要裁定
2. **⚠️ 前缀挂载会把新对话挂到旧对话上**（68 号既有行为，100 号第九节顺带发现）：新对话与旧对话共用相同的 instructions/tools 时，首轮按前缀挂到旧对话的某一轮上。是否收紧待议
3. **⚠️ 重试成功的那次调用没有入库**（109 号第六节）：请求内容相同链值就相同，被当成重复；库里只剩失败那次的半截行
4. **⚠️ 浏览器直连场景下的 QUIC / HTTP/3 绕过**：双端仅拦截 TCP，UDP:443 原样放行且未剥 `Alt-Svc`；浏览器走本机 SOCKS5/HTTP 代理时自动退回 TCP H2 不受影响，无代理直连公网 H3 站点时后续连接会走 QUIC 绕过观测。
5. **🚧 HTTP/2 边角完善（[94 号工单](../../todo/12-09/94-h2-completion-and-acceptance.md)）** 与 **`#flows` 活流页 Linux 对齐**（`flow-status.json` 当前仅 `inspector-runtime` 路径写入，Linux `capture-linux` 尚未写出该快照文件）。
6. **🚧 Linux P1 加固项（87 号）**：`ORIG_BY_SK` / `ORIG_BY_PORT` 升级 `LruHashMap`、容器场景 netns cookie 内核侧过滤、`lis-off-linux.sh` 停止脚本精细化。
7. **❌ Windows 捕获后端（85 号 P2）**。
