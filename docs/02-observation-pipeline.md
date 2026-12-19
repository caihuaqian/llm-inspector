# 02 · 公共观测管线详解：从 `CapturedConnection` 到协议解析与落库（2026-12-17 代码核实版）

> 本文按真实源码逐层拆解三端共享的**用户态观测管线**（`CapturedConnection` 之后的全部数据面与旁路观测面）。
> 模块总览见 [01](01-architecture-modules.md)；平台捕获侧如何产出 `CapturedConnection` 见 [03-macos](03-runtime-macos.md) / [04-linux](04-runtime-linux.md) / [05-windows](05-runtime-windows.md)；浏览器代理链拓扑见 [06-代理链](06-proxy-chain-capture-insertion.md)。

---

## 一、管线核心设计：转发热路径与观测冷路径彻底解耦

旧总览图容易把管线误看成一条串行单链（`运行时宿主 → tls-mitm → llm-protocol → trace-store`）。**真实代码是"宿主编排 + 上下两条解耦通路"**：
- **宿主装配层**（macOS 是 `inspector-runtime`，Linux 是 `inspector-cli::run_capture`）不在数据流的串联路径上：它注入 `PipelineCtx { authority, obs, obs_gate }` 并拉起 `observe` 消费循环，同时持有文件锁、CA、热更新 watcher、1s `flow-status.json` 心跳、QuickJS 方言引擎池与 `Store` 写线程句柄；
- **转发热路径（同步连接级 1:1）**：只做代理握手还原、TLS 加解密、`hyper` H1/H2 流式转发与 WebSocket 1:1 帧中继——**永不等待完整请求/响应缓冲、永不在转发路上做解压或 JSON 解析、存储故障永不传导回应用**；
- **观测冷路径（异步旁路 `mpsc`）**：由 `Tee` / WebSocket 字节桥的切分器以非阻塞 `try_send` 投递字节块与生命周期事件到 `observe` 任务，完成解压、大包磁盘溢写（`SpoolBody`）、协议识别、SSE/方言解析与 SQLite/Blob 两段写。

```text
        inspector-runtime（macOS 桌面宿主 / `llm-inspector runtime`）或 inspector-cli::run_capture（Linux）
        ——— 外层装配宿主，不在数据流串联路径上：注入 PipelineCtx { authority, obs, obs_gate }、
            拉起 observe 消费循环；独占锁、CA、观测闸、配置热重载、1s 心跳都归它管 ———
                       │ 注入                                                                   │ 拉起
                       ▼                                                                      ▼
CapturedConnection ──► transport::entry::handle_captured                              observe 异步接收循环
(TCP 字节流 + 归属      │                                                              (ObsSink mpsc 8192)
 pid/exe + OrigAddr     ├─ ① 3 字节首包分诊（peek 3B，不消费）                              ▲
 + preconnected)        │    ├─ "CON"     ──► HTTP CONNECT 代理腿（verbatim 中继真实代理）   │
                        │    ├─ 0x05 n>=1 ──► SOCKS5 代理腿（端到端协商；账号密码原样中继）  │
                        │    ├─ 0x16 0x03 ──► 直连 TLS 腿（锁定原应用选定 IP，禁重做 DNS）   │
                        │    └─ 其他       ──► 明文 HTTP/1.1 腿（如本机推理端口）             │
                        │                                                                   │
                        ├─ ② tls-mitm（HTTPS 路径，Per-Flow 1:1）                           │
                        │    ├─ 读全 ClientHello 原始字节 → 预解析 SNI + ALPN + ch_fp 指纹  │
                        │    ├─ 非 HTTP ALPN / 静态 mitm_bypass / 拒签熔断 ──► blind_relay  │
                        │    └─ h2 / http/1.1：上游先行真实 TLS 握手 → 拿上游选定 ALPN      │
                        │         → 本地 CA 动态签发叶子证书 + 延迟发同款 ALPN ServerHello  │
                        │                                                                   │
                        └─ ③ transport::forward::serve_observed（明文流 1:1 转发）          │
                             ├─ ObsGate 观测闸：暂停或规则移除后存量连接降级为"仅转发"      │
                             ├─ HTTP/1.1 & HTTP/2：流式转发 + Tee 旁路复制 frame ───────────┼─► HttpObsEvent
                             │    （SSE 作为流式响应体原样逐 chunk 透传）                   │   (Req/Resp/Done)
                             └─ WebSocket（H1 101 Upgrade）：升级后只搬字节，旁路切分器记帧 ─┼─► WsFrame 事件
                                                                                            │   (Responses WS 逐轮落库)
                                                                                            ▼
                        ┌─────────────────── 四轨语义分流（observe + llm-protocol + dialect-js）──────────┐
                        │ 轨道 A · 标准四族 LLM API（Anthropic / OpenAI Responses / Chat / Gemini）       │
                        │   └─ ResponseStart 第一段写 Pending + 拆 contents[] 落内容寻址 blobs/           │
                        │   └─ RequestComplete 一次性解压(gzip/zstd/br) + SseParser + 累积器 → Complete  │
                        │ 轨道 B · QuickJS v4 网页方言（dialect-js，如 WebGemini）                        │
                        │   └─ Rust 热路径匹配 meta → 增量 gunzip 喂沙箱状态机 → emit 两段写 🚧(100号收口)│
                        │ 轨道 C · 未识别形状 LLM（LlmGeneric：命中六键但四家不认领）→ generic_calls 薄行 │
                        │ 轨道 D · 其余非静态未知流量（Unknown）→ 跳过静态资源，按三档策略采样落 samples/ │
                        └───────────────────────────────────────┬─────────────────────────────────────────┘
                                                                ▼
                        trace-store（独立 trace-writer 写线程：强制敏感头脱敏 → traces.sqlite + blobs/ + samples/）
```

---

## 二、L3 / L4 传输层边界：TCP 全透明 vs UDP / QUIC / HTTP/3 现状

> **产品硬边界（`crates/transport/src/lib.rs`）**：LIS **不对外监听任何显式代理端口**（早期研发用的显式代理模式已退役），唯一数据入口是操作系统内核按进程规则截获并交上来的 `CapturedConnection`。

### 2.1 TCP（IPv4 / IPv6 + 本机环回 `127.0.0.1` / `::1`）—— ✅ 1:1 延迟建连

| 机制 | macOS（`LisProvider.swift` + `capture-macos`） | Linux（`capture-linux/ebpf` + `tcp-reassembly`） |
|---|---|---|
| **拦截粒度** | `NETransparentProxyProvider` 出站 TCP 流（显式附加 `127.0.0.1/32` 与 `::1/128` 规则以覆盖本机代理环回腿） | 根 cgroup `connect4`/`connect6` 仅拦 `type_ == SOCK_STREAM(1)`，改写目标为 `FAKE_V4(10.215.0.1)` / `FAKE_V6(fd95::1)` 引流进 `lis0` TUN |
| **短命进程防漏** | 内核同步投递 `sourceAppAuditToken`，无轮询窗 | `sched_process_exec/exit` tracepoint → 256KB `RingBuf`（首条用户态指令前更新 `SELECTED_TGIDS`） |
| **自环豁免** | Rust 侧硬排除宿主与扩展自身 PID | eBPF 内核侧 `SELF_TGIDS` + 用户态双重硬排除 |
| **TCP 延迟 open（81 号）** | `handleNewFlow` 先不调 `tcpFlow.open()`，在 GCD 线程等 agent 对真实目标 `preconnect` 成功后才 `open`；失败直接回 `peerReset` | 用户态 `tcp-reassembly` 栈收到 `SYN` 先挂起不回 `SYN-ACK`，等 `consumer` 对原目标 `preconnect` 成功后才 `accept`，失败直接回 `RST` |

**为什么必须做 TCP 延迟 open？** 如果抢先对应用回"TCP 已连上"，应用就会失去原生 **Happy Eyeballs**（IPv6 不通切 IPv4）和浏览器 **HTTPS-First** 自动回退自愈能力。延迟 open 保证了应用看到的 TCP 成败与直连 100% 一致。

#### 关键差异：从内核出来的到底是不是"TCP 包"？（为什么只有 Linux 需要 `tcp-reassembly`）

两端在进入 `CapturedConnection` **之前**的数据层级完全不同，靠 `CapturedConnection` 抹平为同一种有序字节流：

```text
【macOS】内核协议栈已替我们做完 IP/TCP 重组：
  目标 App ──► macOS 内核 TCP 栈 ──► NEAppProxyTCPFlow.readData()
                                      │ 出来直接是【脱掉 IP/TCP 头的纯应用层字节流】
                                      │（首字节就是 0x16 0x03 / "CONNECT" / 0x05）
                                      ▼
                                FlowPump → capture-ipc(UDS) ──► CapturedConnection

【Linux】eBPF 只扳道不吐包，TUN 吐出的是 L3 裸 IP+TCP 数据包：
  目标 App connect() ──► eBPF(connect4/6) 仅改写目标 IP=10.215.0.1 并记表（控制面扳道）
                     ──► Linux 内核发包进 lis0(L3 TUN 网卡) ──► pump.rs read(/dev/net/tun)
                                      │ 出来是【带 IPv4/v6 头 + TCP 头(SYN/SEQ/ACK/FIN) 的裸 IP 包】
                                      ▼
                          tcp-reassembly（用户态 TCP 协议栈：三次握手/ACK/乱序重组/脱头）
                                      │ 脱壳还原成【纯应用层有序字节流 ReassembledStream】
                                      ▼
                                consumer.rs ──────────────────► CapturedConnection
```

一旦跨过 `CapturedConnection` 进入公共管线（`transport::entry`），上下游代码看到的就 **100% 都是已经脱掉 IP/TCP 头的纯字节流**，再也没有"数据包"的概念了。

### 2.2 UDP / QUIC / HTTP/3 —— ❌ 不拦截、原样直连放行（附实战盲区说明）

经核实双端源码，LIS 当前**完全不处理 UDP**：
- **macOS**（`macos-app/Sources/LisProvider.swift:134`）：`guard let tcpFlow = flow as? NEAppProxyTCPFlow else { return false }` —— 非 TCP 流直接返回 `false` 交还系统原样直连；
- **Linux**（`crates/capture-linux/ebpf/src/main.rs:101, 121`）：`if (*ctx.sock_addr).type_ != 1 { return 1; }` —— `SOCK_DGRAM`（含 DNS 与 UDP:443 QUIC）直接放行；
- **响应头侧**（`crates/transport/src/forward.rs:384`）：`strip_response_hop_by_hop` **未剥离 `Alt-Svc` 响应头**。

**这在实战中会产生截然不同的两种结果**：
1. **CLI 智能体与 SDK（Claude Code / Codex / agy / Python / Node）+ 挂本机代理的浏览器**：
   - 主流 Agent CLI 默认走 TCP（HTTP/1.1 或 HTTP/2）；
   - 浏览器若配置了本机 Clash 等 **SOCKS5（TCP `CONNECT`）或 HTTP `CONNECT` 代理**，浏览器自身会禁用 QUIC、全部退回 TCP 隧道内的 TLS + HTTP/2 —— **因此 100% 落入 LIS 观测范围 ✅**。
2. **未挂代理、直连公网的浏览器（访问 Google / Cloudflare 等启用 HTTP/3 的站点）**：
   - 首轮 TCP 请求收到 `Alt-Svc: h3=":443"` 后，浏览器后续连接会切换到 **UDP:443（QUIC / HTTP/3）**；由于 LIS 对 UDP 直接放行且未阻断 UDP:443 / 未剥 `Alt-Svc`，**直连浏览器的后续 HTTP/3 流量会绕过 LIS 形成观测盲区 ⚠️**（直连调试浏览器方言时需给浏览器加 `--disable-quic`，或后续按需演进"目标进程 UDP:443 拒连逼退 TCP H2"策略）。

---

## 三、入口分诊与代理隧道还原（`transport::entry`）

被捕获的 TCP 流进入 `entry::handle_captured` 后，通过自定义 `PeekIo` **只窥探前 3 个字节（不消费）**进行四路分诊（之所以是 3 字节而非 8 字节，是因为 SOCKS5 客户端 greeting 最短只有 3 字节 `0x05 0x01 0x00`，`peek(8)` 会永久死锁）：

| 首 3 字节特征 | 命中分支 | 协议处理细节与边界（83 号 Verbatim 原则） | 状态 |
|---|---|---|---|
| `"CON"` (`0x43 4F 4E`) | **本地 HTTP `CONNECT` 代理腿** (`handle_connect_flow`) | 读取完整 `CONNECT host:port HTTP/1.1` 请求头原始字节 → **逐字节原样转发**给本机代理（如 `127.0.0.1:1081/7890`）→ 读取代理真实应答**原样回传应用**：仅当状态码为 `200` 时在已通隧道上进入 `mitm_1to1`；若代理回 `407/502` 应用收到真实报错后干净结束（绝不伪造 `200`）。 | ✅ |
| `0x05, NMETHODS>=1` | **本地 `SOCKS5` 代理腿** (`handle_socks5_flow`) | 扮演代理完成无认证 greeting（`0x05 0x00`），解析 `CMD=CONNECT(0x01)` 的目标域名/IPv4/IPv6（保留原始请求字节）→ 向真实本机 SOCKS5 代理发起握手并 **verbatim 中继 `CONNECT` 请求与真实应答** → 隧道打通后进入 `mitm_1to1`。<br>*边界*：不支持 SOCKS5 账密认证（`0x02`）与 `UDP ASSOCIATE`（`0x03`，遇之如实回错误码拒绝）。 | ✅ |
| `0x16, 0x03` | **直连 `TLS` 腿** (`handle_tls_flow`) | 锁定原应用 `connect()` 时选定的目标 `SocketAddr`（`pin`，**绝不用 SNI 重做 DNS**，防止破坏应用侧地址选择与代理 fake-ip），直接进入 `mitm_1to1`。 | ✅ |
| 其他任意字节 | **明文 `HTTP/1.1` 腿** (`handle_plain_flow`) | 对原目标建立 1:1 明文 TCP 连接（`http1::handshake`），直接进入 `serve_observed`（覆盖本机 Ollama / vLLM / LiteLLM 等明文服务）。 | ✅ |

---

## 四、TLS MITM、ALPN 协议对齐与盲隧道（`tls-mitm` + `entry::mitm_1to1`）

每一条进入 `mitm_1to1` 的加密流都严格遵循 **Per-Flow 1:1（一客户端流 = 一独享上游连接，无跨流全局连接池）** 与 **上游先行（延迟 `ServerHello`）** 五步法：

1. **手工读全 `ClientHello` TLS Record 原始字节**（`read_client_hello_records`）：因为 `rustls` 消费握手字节后不外露原文，先手工缓存在内存并调 `inspect_client_hello` 提取客户端的 `SNI`、`ALPN offers` 与 `ch_fp` 栈指纹。
2. **三类不可解密/免解密连接自动转盲隧道**（`blind_relay`，83 号任务三 + 123 号）：
   - ① 非 HTTP ALPN：LIS 仅服务 `SERVABLE_ALPN = ["h2", "http/1.1"]`，客户端显式声明 `webrtc` 等非 HTTP ALPN 时直接旁路；
   - ② 静态 `mitm-bypass.json` 规则：命中域名/IP/端口/进程通配规则的连接零握手尝试直接旁路；
   - ③ 握手证书拒签自动熔断（Auto-Bypass Circuit Breaker）：按 `(process, sni/host, ch_fp)` 追踪证书拒签（TLS Fatal Alert 或连续握手静默 EOF），自动开启自适应 TTL 旁路窗口（`HalfOpen` 到期单连接探测自愈），兼顾应用登录/Pinning 接口连通性与同主机 LLM API 观测。
   - 命中任一条件时，把刚读出的 `ClientHello` **原始字节回放写进上游 TCP**，随后 `tokio::io::copy_bidirectional` 裸字节透传到底（应用连接不断、零明文观测）。
3. **零外发窥探握手**（`PrefixIo` + `peek_hello`）：通过 `PrefixIo` 把原始字节回喂给 `rustls::server::LazyConfigAcceptor`，此时**尚未向客户端发送任何 1 字节 `ServerHello`**。
4. **上游先行真实 TLS 握手**（`connect_upstream` → `tls_connect`）：
   - 使用系统原生根证书库（`rustls-native-certs`），携带客户端原始 `SNI` 与过滤后的 ALPN offers 连接真实上游；
   - 若上游建连或证书校验失败，直接丢弃未应答的客户端流——客户端看到的是真实的握手中断，而非伪造成功后再报 `502`。
5. **ALPN 1:1 镜像签发动态证书**（`complete_tls`）：
   - `DynamicCertAuthority` 用 `~/.llm-inspector/ca` 根证书动态签发匹配该域名 SAN 的叶子证书（`rcgen` 生成 + `moka` 内存缓存）；
   - **上游选定了什么 ALPN，就只向客户端通告同一个 ALPN**（严格保持 `H2 ↔ H2` 或 `H1 ↔ H1`，绝不跨协议强转）。

---

## 五、L7 应用传输协议与旁路复制（`transport::forward` + `ws`）

TLS 解密后的明文流进入 `serve_observed`（基于 `hyper_util::server::conn::auto::Builder` 自动识别 H1/H2 preface + `with_upgrades()`）：

### 5.1 协议支持明细

| L7 协议 / 机制 | 转发热路径行为 | 旁路观测路径行为 | 状态 |
|---|---|---|---|
| **HTTP/1.1** | `http1` 1:1 上游（开启 `with_upgrades`）；支持同连接 keep-alive 多请求（以 `(flow_id, req_n)` 严格隔离归属）；保留应用原始 `Host` 头（origin-form）；双向剥离 `connection`（含指名头）、`keep-alive`、`transfer-encoding`、`te`、`proxy-authorization`。 | `RequestStart` → 请求 `Tee` 逐帧发 `RequestChunk` → `ResponseStart` → 响应 `Tee` 逐帧发 `ResponseChunk` → 流尾发 `RequestComplete` 结账。 | ✅ |
| **HTTP/2** | `http2` 1:1 上游；客户端与上游均放宽 `max_frame_size = 1MB`、`max_header_list_size = 1MB`（兼容 Google 等 `>16KB` 巨型 Cookie 头）；`send_request` 锁外 `await` 支持**单连接多 Stream 并发复用**；自动剥除 `Host` 头并省略 `:443/:80` 默认端口防 Google GFE `PROTOCOL_ERROR`。 | 与 HTTP/1.1 完全同构：每个 H2 Stream 分配独立递增 `req_n`，并发交错的 DATA 帧按 `(flow_id, req_n)` 准确分桶重组。 | ✅<br>*(边角完善见 94 号 🚧)* |
| **SSE (`text/event-stream`)** | 在 H1 / H2 下均作为普通流式响应体，每收到一个网络 chunk 立即 `poll_frame` 往下游推，**零缓冲延迟**；代理腿已设 `TCP_NODELAY`。 | 原始字节进 `FlowTracker.response_raw`（`SpoolBody`），请求结束时由 `llm-protocol::SseParser` 统一做跨 chunk 行重组与事件解析。 | ✅ |
| **WebSocket（H1 `101 Upgrade`）** | `ws::is_ws_upgrade` 识别升级头 → 回插 `Connection: Upgrade` 与 `Upgrade: websocket` 原值发往上游（保留 `Authorization` / `Cookie` / `OpenAI-Beta` 等全量头）→ 非 `101`（如 `401`）原样透传；收到 `101` 后双侧 hijack，之后**只搬字节**（109 号）：旁路的只读切分器按 RFC 6455 分帧，协商了 `permessage-deflate` 就按方向解压，只为记录。连接真正结束才报流结束。 | **Responses WebSocket 逐轮落库**（100 号 C）：客户端 `response.create` → `Pending` 行；服务端事件喂 `ResponsesAccumulator`，终态结案；连接在终态前断开按 `interrupted` 结案。握手本身只记成事件，不多出行。 | ✅ |
| **WebSocket over H2（RFC 8441） / gRPC** | `te` 头当前被无条件剥离（尚无 HTTP trailer 透传能力）；未开启 H2 Extended CONNECT。 | 未支持。 | ❌ |

### 5.2 52 号动态观测闸（`ObsGate`）与无损背压
- **动态停观测不断连接**：用户在 UI 点暂停或把某进程从监听规则移除时，已建好的长连接不能掐断；`serve_observed` 在每个新 HTTP 请求开始时查一次 `ObsGate(pid, exe_path)`，若已不在规则内则将该请求的 `obs` 替换为 `ObsSink::disabled()` —— **连接继续透明转发，零观测开销**。
- **有界通道与丢帧诚实标记**：`ObsSink` 为容量 8192 的通道；流式 chunk 采用 `try_send` 绝不反压卡死应用转发，一旦极端高压满溢丢帧，`Tee` 的 `dropped` 原子位会置脏，结账时诚实标记 `Truncated` 而非静默残缺。

---

## 六、异步观测循环与四轨语义解析落库（`observe` → `trace-store`）

`observe::spawn_observer_with_store` 单任务消费所有 `SinkEvent`，维护 `(flow_id, req_n) -> FlowTracker` 与 `flow_id -> (pid, exe, host)` 归属表：

### 6.1 大包溢写与压缩编码支持
- **内存保护（`SpoolBody`）**：小包驻留内存，超出阈值自动溢写至 `~/.llm-inspector/tmp/` 临时文件，彻底取消早期 4MB 硬截断，200KB～数 MB 的超长上下文请求与响应均可完整落盘。
- **压缩解码（仅在观测侧解压，转发侧原样不动）**：
  - 112 号起统一在 `observe/decode.rs`：`gzip` / `zstd` / `br` / `deflate` / `identity`，请求体和响应体都解，标准四族与 JS 方言共用同一套增量解码器——**上层永远只看明文**。

### 6.2 四轨分流与落库机制

1. **轨道 A · 标准四族 LLM API（`crates/llm-protocol`）—— ✅ 已投产**
   - **协议裁决（107 号）**：URL 只用来查 `~/.llm-inspector/routes.json`（自上而下、首条命中：`ignore` / 单协议 / 候选数组 / `auto` / `dialect:<文件名>`；官方端点清单是这张表的默认规则，不再写死在代码里）。响应开始时解压一次、解析一次，按**路由 × 请求体形状**定协议（`arbitrate.rs`：六键门槛一票否决 → 硬结构 → 形状贫血的 `messages` 四级消歧：请求头 → 路由倾向 → URL 后缀 → 模型名）。响应头几个字节与请求侧判断不符时以响应为准。命中 `ignore` 的请求不建 tracker。
   - **54/60/68 号两段写与前缀哈希链去重**：
     - **第一段（`ResponseStart`）**：请求体已收齐 → `canonical::map_request` 拆解为 8 类定长 67 字符内容块（`sy_`/`tl_`/`ur_`/`tr_`/`tc_`/`rs_`/`th_`/`rw_`）写入内容寻址文件 `blobs/<contentId>`，计算累积链哈希（`th_` 跳过）并发 `StoreEvent::CallStart` → `calls` 表立即可见 `Pending` 行（利用 `chain_id` / `chain_m1` / `chain_prefixes` 自动前缀挂载裁剪历史 `delta`）；
     - **第二段（`RequestComplete` / `FlowEnd`）**：在 `spawn_blocking` 线程池一次性解压响应体 → `SseParser` 切帧 → 对应协议累积器（`AnthropicAccumulator` / `ResponsesAccumulator` / `ChatCompletionsAccumulator` / `GeminiAccumulator`）归一化提取快照、停止原因与五家统一口径 Token 用量（含 `cache_read_in_input` 标记）→ 响应快照落 `blobs/<sha256>`，发 `StoreEvent::LlmCall` 将 `Pending` 行更新为 `Complete`。

2. **轨道 B · QuickJS v4 网页/私有协议方言（`crates/dialect-js` + `observe/v4.rs`）—— ✅（100 号、107 号）**
   - `~/.llm-inspector/dialects/*.js` 只导出 `createAccumulator`，**不声明 URL**。哪条 URL 归它、会话键、来源、提供方名，全由 `routes.json` 里指向它的路由给（107 号）；换反代域名改路由表，不动脚本。装载与热重载只读文件算指纹，不碰 JS
   - **按需起引擎**：只有被启用的方言路由引用到的脚本才起 QuickJS；每条方言路由一个引擎实例，同一条脚本可被多条路由复用。路由上的 `enabled` 是路由与方言唯一的启停开关；改脚本或点「重载 JS」换新引擎，在途会话按原版本收尾
   - 命中后按会话键（路由给的 `query:<参数名>` 或 `flow`）派发 `onRequest` / `onResponseChunk` / `onFlowClose` / `onTick` / `onSessionEnd`；JS 状态机通过 `handlers.emit({ type: "call_start" | "call_end" | "error", ... })` 回推，宿主落成两段写（100 号）
   - 方言路由**独占**：不走标准协议的结账，也不再往 `unknown_samples` 双写；`auto` 仲裁出的结果绝不回写路由表
3. **轨道 C · 未识别形状的 LLM 请求（`Provider::LlmGeneric`，69 号）—— ✅ 已投产**
   - 请求体命中 LLM 六键指纹、但四家标准形状均不认领（如部分私有包装网关）：写入 `generic_calls` 薄行（记录 host/path/model/体量 + 请求/响应双向内容寻址 blob），不混入 `calls` 主表以免污染 Token 统计。

4. **轨道 D · 非 LLM 未知流量采样（`Provider::Unknown`，33 号）—— ✅ 已投产**
   - 先过滤跳过 `image/*`、`font/*`、`audio/*`、`video/*`、`text/css`、`*javascript*` 等静态资源；
   - 按运行时可热更的 `UnknownPolicy` 三档分流：
     - `Sample`（默认）：按 `host + 归一化路径（ID 段归一为 {id}）` 每类滚动保留最近 5 条进 `unknown_samples` 表；
     - `Full`（协议逆向/开发态）：按 `record_host` 收窄，将成对原始请求+响应落盘至 `samples/*.json`（单样本上限 2MB，长轮询流每空闲 3s 且新增 ≥2KB 自动追加增量快照）；
     - `Off`：零落盘。

### 6.3 存储写线程最后防线（`crates/trace-store`）
- **独立 `trace-writer` 线程**：单线程串行消费 `std::sync::mpsc` 队列写入 SQLite（WAL 模式，读侧 `inspector-api` 只读连接高并发无锁互不阻塞）；
- **强制脱敏兜底**：`Authorization`、`Proxy-Authorization`、`x-api-key`、`Cookie`、`Set-Cookie` 等敏感凭据在存储层强制脱敏（`--redact` 控制样本脱敏）；
- **崩溃悬空自愈**：进程启动时自动清扫超过 1 小时的陈旧孤儿 `Pending` 行，如实结案为 `stop_reason = 'interrupted'`；root 权限写入用户目录的样本文件自动 `chown` 归还目录属主。

---

## 七、全栈协议与能力支持矩阵（速查表）

| 层级 | 协议 / 特性 | 当前状态 | 代码落点与说明 |
|---|---|---|---|
| **L3 网络层** | IPv4 / IPv6（含环回 `127.0.0.1`、`::1`） | ✅ 支持 | mac 显式 loopback `NENetworkRule`；linux `connect4`/`connect6` + `FAKE_V4`/`FAKE_V6` |
| **L4 传输层** | **TCP**（1:1 延迟 open，保 Happy Eyeballs） | ✅ 支持 | `LisProvider.swift` `lis_flow_ready` / `tcp-reassembly` SYN 门控 |
| **L4 传输层** | **UDP / QUIC / HTTP/3** | ❌ 原样放行（不拦截） | mac 非 TCP `return false`；linux 仅拦 `SOCK_STREAM`。代理腿下浏览器自动退回 TCP H2 可测；**浏览器直连遇 `Alt-Svc: h3` 升级后会绕过观测** |
| **代理隧道层** | 本机 **HTTP `CONNECT`** 代理腿 | ✅ 支持 | `entry::handle_connect_flow`（请求与真实代理应答 verbatim 中继，支持 `407` 原样透传） |
| **代理隧道层** | 本机 **SOCKS5 `CONNECT`** 代理腿（无认证） | ✅ 支持 | `entry::handle_socks5_flow`（支持域名/v4/v6，请求与应答 verbatim 中继） |
| **代理隧道层** | SOCKS5 账密认证 (`0x02`) / `UDP ASSOCIATE` (`0x03`) | ❌ 不支持 | 握手期如实返回拒绝码 |
| **代理入口** | LIS 自身作为显式 HTTP/SOCKS 代理监听端口 | ⏹ 已退役 | Phase 1 研发脚手架已移除；产品仅走 OS 透明捕获入口 |
| **TLS 层** | TLS 1.2 / TLS 1.3 动态证书 MITM（上游先行） | ✅ 支持 | `tls-mitm`（`rustls` + `aws-lc-rs` + `rcgen` + `moka` 缓存，ALPN 1:1 镜像） |
| **TLS 层** | 非 HTTP ALPN（如 `webrtc` / 自定义 TLS 协议） | ✅ 盲隧道透传 | `entry::blind_relay` 回放 `ClientHello` 原始字节 + 双向裸拷贝，不断连 |
| **TLS 层** | 服务端要求 mTLS 客户端证书 / 证书固定 (Pinning) | ❌ 无法 MITM | 握手失败按真实断连反馈客户端 |
| **L7 应用层** | **HTTP/1.1**（含 keep-alive 多请求流水、明文 HTTP） | ✅ 支持 | `forward::serve_observed` + `(flow_id, req_n)` 归属 |
| **L7 应用层** | **HTTP/2**（TLS ALPN `h2`，含多路并发 Stream、1MB 大头） | ✅ 支持（🚧 94 号完善边角） | `upstream_conn::h2_handshake` + `hyper` auto server；明文 `h2c` 不支持 |
| **L7 应用层** | **SSE (`text/event-stream`)** | ✅ 支持 | 转发层零缓冲逐帧透传；观测层 `llm-protocol::SseParser` 重组 |
| **L7 应用层** | **WebSocket（HTTP/1.1 `101 Upgrade`）** | 🚧 **转发 ✅ / 协议落库 ❌** | `ws::finish_ws_upgrade_1to1` 双侧 hijack 帧桥与 `WsFrame` jsonl 记录已通；**WS 帧→Responses 解析进 `calls` 表待 100 号实施** |
| **L7 应用层** | WebSocket over H2 (RFC 8441) / gRPC (`te: trailers`) | ❌ 不支持 | `forward.rs` 当前剥离 `te` 头 |
| **内容编码** | `gzip` / `zstd` / `br` (Brotli) / `deflate` / `identity` | ✅ 支持（112 号） | 转发保持原压缩字节；观测侧在 `observe/decode.rs` 统一解开，标准四族与 JS 方言都只看明文 |
| **LLM 语义层** | Anthropic Messages / OpenAI Responses(HTTP 与 WebSocket) / Chat Completions / Gemini | ✅ 支持 | URL 查 `routes.json`（107 号）+ 请求体形状裁决；`LIS-Call/1` 内容寻址前缀链去重 |
| **LLM 语义层** | QuickJS v4 网页/私有方言（如 Gemini Web） | ✅（100 号、107 号） | 脚本是纯解码器，URL 规则在 `routes.json`；沙箱与热重载就绪，落库走两段写 |
