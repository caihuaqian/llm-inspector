# 06 · 代理链场景的捕获插入分析：Edge→SOCKS5→Clash→节点 拓扑（2026-12-14 修订版）

> 背景：真实环境里浏览器访问 chatgpt.com 等走 Edge → SOCKS5 → Clash（本机）→
> 境外节点 的代理链。本文逐跳拆解协议，分析透明 LIS 在此链上的真实观测能力
> （**含 2026-12-14 重要修正**：初版误判"SOCKS5 腿失明"，实为 26-P0 已实现），
> 并给出 h2 + 方案的测试路径。
>
> 关联：[01 模块总览](01-architecture-modules.md) · [02 公共观测管线](02-observation-pipeline.md) · [94 h2 完善](../../todo/12-09/94-h2-completion-and-acceptance.md)
> 实现依据：`crates/transport/src/entry.rs`（3 字节分诊 → CONNECT 腿/SOCKS5 腿/TLS 腿/明文腿）

---

## 一、基础事实：这条链上的协议分层

```text
┌──────┐    ①    ┌──────┐    ②    ┌──────┐    ③    ┌──────────┐
│ Edge │ ──────► │Clash │ ──────► │ 节点  │ ──────► │ chatgpt  │
└──────┘  本机   └──────┘  公网   └──────┘        └──────────┘
```

| 跳 | 传输 | 隧道协议 | 隧道内装的 |
|---|---|---|---|
| ① Edge→Clash | TCP（127.0.0.1:7890） | **SOCKS5**（CONNECT 带域名，DNS 由 Clash 代解） | Edge 的 **TLS 1.3**（SNI+ALPN）→ 里面是 **HTTP/2**（HPACK+DATA 帧+多路复用+SSE） |
| ② Clash→节点 | TCP（公网） | **节点协议**（trojan=TLS 壳包口令+目标+载荷；vmess/ss/reality/hysteria2 同类） | ① 的完整字节流原封再套一层 |
| ③ 节点→chatgpt | TCP :443 | 无（裸 TLS） | Edge 的 TLS 1.3 → h2 → SSE |

核心心智模型：**隧道套隧道，TLS 永远端到端**；SOCKS5/节点协议只搬运不解密。
QUIC 天然不存在（Edge 的 SOCKS5 客户端只走 TCP）。

## 二、透明 LIS 在此链上的真实行为（修正版）

**LIS 不是链上的一跳**，蹲在内核层（mac=NE / linux=eBPF connect 改写）按进程
规则接管 TCP。被捕获连接的**前 3 个字节**决定走哪条腿（entry.rs 分诊）：

```text
被捕获流（Edge → 127.0.0.1:7890）
   │ peek(3)
   ├─ "CON"（0x43 4F 4E）────► CONNECT 腿（83 号任务二）
   │     · 解析 CONNECT host:port（拿到真实目标域名）
   │     · 与真实代理 verbatim 中继握手（Clash 照常收到请求、照常分流）
   │     · 隧道建立后：peek ClientHello → 动态证书 → MITM → 观测 ✅
   │
   ├─ 0x05 0x01 …（SOCKS5 greeting）──► SOCKS5 腿（26-P0）
   │     · 应用侧：应答选无认证、解析 CONNECT 请求（拿目标域名）
   │     · 代理侧：连真实 Clash，合成 greeting + 请求 verbatim 中继，
   │       真实应答原样回应用
   │     · 之后与 CONNECT 腿同构：隧道内 MITM ✅
   │
   ├─ 0x16 0x03（TLS）───────► 直连 TLS 腿（at/claude/curl 的常态）✅
   │
   └─ 其他 ─────────────────► 明文 HTTP 腿 / BLIND_TUNNEL
```

### 逐点观测能力（修正后的表）

| 规则选谁 | 实际效果 |
|---|---|
| **选 Edge（浏览器）** | ✅ **全量观测**：SOCKS5 腿解出目标 + 隧道内 MITM；h2 照常协商；Clash 分流不受影响（握手 verbatim 中继，它看到的还是原请求） |
| **选 claude/codex（配了 HTTP 代理）** | ✅ CONNECT 腿，同理（用户 2026-12-14 实测确认） |
| **选 Clash 本身** | ❌ 瞎（其出站是 trojan/vmess 私有协议，两层密文套娃，无解析器）——但**没有理由抓它**，抓 Edge 就够了 |

> 平台注：环回（loopback）腿两平台都通——mac 19 号实测形态（环回腿：agent→
> 本机代理）、linux eBPF 对 127.0.0.1 的 connect 改写 e2e 验证过。

### "在 TLS 路径上"的原理表述（修正）

透明 LIS 能否看内容，取决于**被捕获流的前导是否自描述**：
- 前导是 TLS ClientHello（直连）→ 直接站在 TLS 路径上 ✅
- 前导是 CONNECT/SOCKS5 握手（代理形态）→ **先扮代理服务器把隧道接过来，
  再在隧道里站上 TLS 路径** ✅（这正是 entry.rs 分诊双腿做的事）
- 前导是私有协议（trojan）→ 无法解，盲 ❌

## 三、显式 LIS（独立 SOCKS5/HTTP 监听）——降级为可选

初版曾以此为主方案（基于"透明失明"的错误前提）。现状下其剩余价值仅剩：

- 跨设备场景：把手机/其他机器的代理指向 LIS（透明形态够不着别的设备）
- 目标进程无法被规则选中/环回不可捕获的特殊环境

本机 Edge→Clash 链**不再需要**它。95 号工单撤回"刚需"定位，如无跨设备需求不立。

## 四、h2 测试路径（修正后，零新代码）

| 方案 | 可行性 | 说明 |
|---|---|---|
| **透明 LIS + Edge(SOCKS5→Clash) + 规则选 Edge** | ✅ **今天就能跑** | SOCKS5 腿 → MITM → h2 全链路；Clash 分流无感；方言解析照常 |
| 透明 LIS + Edge 直连 | ✅（协议面） | chatgpt 直连不通（挂 Clash 的原因）；换国内 h2 端点可行 |
| `--disable-quic` | 不需要 | SOCKS5 本身就掐死了 QUIC |
| 节点侧部署 linux LIS | ⚠ | 可行但两端 CA 须统一，无必要 |

**94 号测试矩阵相应补一格**：真实面手测 = Edge + Clash 链 + 规则选 Edge +
现有 dialects（web-gemini.js 等），验证 SOCKS5 腿下 ALPN=h2、SSE 流式、
多路复用与 calls 落库。

## 五、已验证据链

- 用户实测：claude/codex 配 HTTP 代理（CONNECT 形态）→ 内容可见 ✅
- 代码依据：`entry.rs` L65-80 三字节分诊（注释含 2026-12-05 SOCKS5 3 字节
  打招呼实测坑）；`handle_connect_flow`（83 号任务二 verbatim 中继）；
  `handle_socks5_flow`（26-P0 同构实现）
- 待补实测（94 号范围）：Edge+Clash 形态下 alpn=h2 断言 + 方言 calls 落库

## 六、修订记录

- 2026-12-14 初版：误判 SOCKS5 腿失明（未读 entry.rs 分诊即下结论），
  据此推出"显式 LIS 为刚需"的 95 号提案
- 2026-12-14 修订（本版）：据 entry.rs 实码与用户 CONNECT 实测修正——
  透明形态已覆盖 CONNECT/SOCKS5 两种代理腿；95 号降级可选；h2 测试路径
  更新为零新代码可达
