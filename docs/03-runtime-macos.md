# 03 · 运行时分析 · macOS（2026-12-14）

> 进程 / 端口 / 前后端 / 进程间与内核态交互。模块归属见 [01](01-architecture-modules.md)，公共观测管线见 [02](02-observation-pipeline.md)。

## 一、进程与监听总览

```text
┌─────────────────────────── macOS 用户态 ───────────────────────────────────────────┐
│                                                                                    │
│  ① LLM-Inspector.app / llm-inspector-ui（宿主，菜单栏常驻）                         │
│     ├─ 内嵌 serve（inspector-api） ── 监听 http://127.0.0.1:8642 ──────────────┐    │
│     │    ├─ GET /api/calls|summary|stats|detail|blob|runtime-config            │    │
│     │    ├─ GET /api/events   (SSE, 1s 轮询 sqlite 新行推送)                    │    │
│     │    ├─ PUT /api/runtime-config（写 ~/.llm-inspector/runtime-config.json）   │    │
│     │    └─ GET /*            (ui/dist 静态资源, include_dir 嵌入)              │    │
│     ├─ 观测总装宿主（inspector-runtime：装配 TLS MITM/解析/插件/落库）             │    │
│     └─ 监听 UDS：~/.llm-inspector/agent.sock（控制）+ agent-flow.sock（流数据）    │    │
│                                                                                    │    │
│  ② dev.llminspector.app.network-extension（系统扩展，sysextm 托管）                │    │
│     ├─ LisProvider: NEAppProxyProvider                                             │    │
│     │    · handleNewFlow(NEAppProxyTCPFlow) → should_claim 规则判定               │    │
│     │    · 命中 → 经 capture-ipc 帧协议送往 agent.sock/agent-flow.sock            │    │
│     │    · 失败/不选中 → 原字节直连（flow 自带读写下场，透明放行）                  │    │
│     └─ FlowPump：flow ↔ socketpair 字节泵（壳层拷贝，无业务）                      │    │
│                                                                                    │    │
│  ③ 目标应用（claude / codex / agy / at / 浏览器…）                                  │    │
│     └─ 出站 TCP：规则选中 → 被 NE 透明接管                                          │    │
└────────────────────────────────────────────────────────────────────────────────┘     │
                                                                                       ▼
                                                       浏览器 http://127.0.0.1:8642/#calls
```

## 二、用户态 ↔ 内核态交互（捕获如何拿到流量）

```text
 目标 App ── connect(fd, 真实API:443)
    │
    ▼
┌─ 内核：NetworkExtension 透明代理路径 ────────────────────────────────────┐
│  系统扩展声明为 NEAppProxyProvider（transparent proxy 类 provider）        │
│  → 内核把匹配网络规则的 TCP 流重定向给扩展，App 侧"看起来已连上"            │
└──────────────────────────┬───────────────────────────────────────────────┘
                           ▼ NEAppProxyTCPFlow（读=App→远端；写=远端→App）
                 LisProvider.handleNewFlow
                           │
                 should_claim(规则求值)  ◄── 规则热源：~/.llm-inspector/runtime-config.json
                           │                （扩展侧 watcher；agent_pid/自身 pid 硬排除）
              ┌────────────┴────────────┐
           未命中                      命中
              │                          │
        flow 原字节直连            capture-ipc UDS 握手帧（pid/exe/目的地）
        （App 无感知继续）              │
                                agent-flow.sock 双向流字节（保背压/半关闭）
                                     ▼
                          agent 观测管线（宿主进程内）
                                     │
                        ① tls-mitm：LazyConfigAcceptor peek ClientHello
                           → SNI → CA 动态叶子证书 → 双侧 rustls
                           → 上游连真实 API（系统根）
                        ② llm-protocol SSE 解析 → LlmCall 事件
                        ③ trace-store → traces.sqlite(WAL)+jsonl+samples
                                     ▼
                          serve(同进程) 读库 → SSE 推浏览器
```

**CA 信任**：`~/.llm-inspector/ca/ca.pem` 需用户显式信任（`llm-inspector ca trust` →
`security add-trusted-cert`，登录钥匙串，免 sudo；可 `ca untrust` 逆操作）。

## 三、文件通道（进程间协作的事实源）

| 文件（`~/.llm-inspector/`） | 写者 | 读者 | 语义 |
|---|---|---|---|
| `runtime-config.json` | serve(PUT) | 扩展 watcher / serve | 规则+策略热更（版本号单调） |
| `runtime-config.applied.json` | 扩展 watcher | serve/UI | 应用回执（版本+时间戳+filters） |
| `capture-status.json` | 扩展（1s 心跳） | UI/运维 | claimed/passed 计数与存活 |
| `agent-status.json` | 宿主 agent | UI/运维 | pid/ready/paused 心跳 |
| `agent.log` | 宿主 agent | 运维 | TUNNEL_OK/FORWARD_UP/RESPONSE_DOWN 等 |
| `traces.sqlite{-wal,-shm}` / `traces.jsonl` / `samples/` / `blobs/` | trace-store | serve/export | 数据面 |
| `ca/ca.pem`、`ca/ca.key` | ca init | tls-mitm | MITM 根（key 0600） |

## 四、扩展生命周期（激活/更新/恢复）

```text
构建:  macos-app/build.sh（重打包+ad-hoc 签名——每次签名不同）
激活:  宿主启动 → OSSystemExtensionRequest → 系统设置用户批准 → sysextm 拉起扩展
更新:  二进制变了必须 lis-clean → lis-up（签名不匹配会卡旧暂存；clean 不碰数据）
复活:  同二进制下扩展死亡 → kill 宿主 + lis-up 直接重新激活（无需 clean/批准）
运维:  lis-off.sh 停捕获；NE 死亡鉴别看 capture-status 心跳 vs agent-status 心跳
```

## 五、已知问题（mac 侧）

- NE 于 12-13 12:53 曾被有序终止且全部注册变 `[terminated waiting to uninstall]`，
  触发者不可考（无 crash report/无日志留存）；复发时第一动作：
  `log show --last 5m --predicate 'sender == "sysextm"'`
- serve 的 `applied.json` 回执在宿主重启后不重写（capture 实际已应用旧版本配置）
- 目标应用在捕获空窗期建立的直连存量连接，NE 复活后不接管（新连接语义）
