# 04 · 运行时分析 · Linux（2026-12-14，ARM64 Linux 实测形态）

> 进程 / 端口 / 前后端 / 用户态↔内核态交互。模块归属见 [01](01-architecture-modules.md)，公共观测管线见 [02](02-observation-pipeline.md)。

## 一、进程与监听总览

```text
┌──────────────────────────── Linux (root) ─────────────────────────────────────────┐
│                                                                                   │
│  ① llm-inspector capture（CLI 进程，需 CAP_NET_ADMIN/RAW/BPF/PERFMON；root 直跑）  │
│     ├─ eBPF 加载器（aya）：5 个程序 + 5 个 map + 1 个 RingBuf（见 §三）             │
│     ├─ pump：读写半持有 TUN fd（lis0）                                             │
│     ├─ tcp-reassembly 栈：SYN 门控（81 号延迟 open）                               │
│     ├─ consumer：FAKE→真实目的地还原 + preconnect + accept/refuse                  │
│     ├─ proc_events 任务：RingBuf→eval_one_proc→SELECTED_TGIDS（µs 级）             │
│     ├─ config watcher：1s 热检+心跳 / 5s 差集对账                                  │
│     └─ 观测管线（inspector-cli::run_capture 装配：transport→tls-mitm→llm-protocol…） │
│                                                                                    │
│  ② llm-inspector serve（只读，独立进程）── 监听 http://127.0.0.1:18081（部署值）    │
│     ├─ REST：/api/calls · /summary · /stats · /runtime-config · /blob · …          │
│     ├─ SSE：/api/events（1s 轮询 max_call_id，新行/结案行推送）                     │
│     └─ 静态：ui/dist（include_dir 嵌入；platform=linux → 双模式设置页）             │
│                                                                                    │
│  ③ 目标进程（at 常驻 / claude.exe 短命 / curl …）                                   │
│  ④ 观察者浏览器（经 ssh -L 18081 隧道访问 ②）                                       │
└───────────────────────────────────────────────────────────────────────────────────┘
```

## 二、用户态 ↔ 内核态：全部交互点

```text
                 ┌────────────────────── 内核态 ──────────────────────┐
 目标进程 A       │                                                     │
 execve(at) ────►│ tracepoint sched/sched_process_exec                │
                 │  （成功装载后、首条用户态指令前触发）                  │
                 │   └─► PROC_EVENTS(RingBuf 256KB) ──8B{tgid,EXEC}──┼──► 用户态
 进程退出 ──────►│ tracepoint sched/sched_process_exit (pid==tgid)    │
                 │   └─► PROC_EVENTS ──8B{tgid,EXIT}──────────────────┼──► 用户态
                 │                                                     │
 connect(443) ──►│ cgroup/connect4/6（根 cgroup 挂载，仅 SOCK_STREAM）  │
                 │   should_intercept:                                │
                 │     SELF_TGIDS 命中→放行（永不自环）                 │
                 │     SELECTED_TGIDS 命中→                           │
                 │       ORIG_BY_SK[sk] = {真实dst, tgid}              │
                 │       改写目的地 = FAKE_V4 10.215.0.1 / FAKE_V6     │
                 │  未命中 → 原样放行（直连）                            │
                 │                                                     │
 SYN(FAKE) ─────►│ 路由 10.215.0.0/24、fd95::/64 → dev lis0            │
                 │   └─► TUN 字节流 ──────────────────────────────────┼──► pump
                 │                                                     │
                 │ sockops TCP_CONNECT_CB（SYN 发出前）                 │
                 │   远端==FAKE → ORIG_BY_PORT[本地端口] = ORIG_BY_SK   │
                 │                    （两级交接，免疫 sk 指针复用）     │
                 └─────────────────────────────────────────────────────┘

 用户态回程：栈发出的 ACK/SYN-ACK/数据 ── pump ──► write(/dev/net/tun) ──► 内核 ──► 目标进程
```

## 三、eBPF 对象清单（capture-linux-ebpf）

| 名字 | 类型 | 作用 |
|---|---|---|
| `lis_connect4` / `lis_connect6` | CgroupSockAddr | 出站 TCP connect 目的地改写 FAKE（91 号起 DstEntry 带 tgid） |
| `lis_sock_ops` | SockOps | TCP_CONNECT_CB 发布 端口→原目的地 |
| `lis_sched_exec` | TracePoint | execve 事件 → RingBuf（首条指令前，零竞态根源） |
| `lis_sched_exit` | TracePoint | 进程退出（内核侧滤线程）→ RingBuf |
| `SELECTED_TGIDS` | HashMap | 选中进程集（用户态写、connect 查） |
| `SELF_TGIDS` | HashMap | 自身豁免（启动即写，双重硬排第二重） |
| `ORIG_BY_SK` / `ORIG_BY_PORT` | HashMap | 原目的地两级交接（91 注：待换 LRU） |
| `PROC_EVENTS` | RingBuf 256KB | 生命周期事件流（全 CPU 严格 FIFO） |

## 四、一条 LLM 调用的完整生命周期（时序）

```text
at 进程        内核            capture 用户态                    serve        浏览器
  │ execve ──► tracepoint ──► RingBuf ──► eval_one_proc           │             │
  │            (T=0)            (读 /proc exe+cmdline,           │             │
  │                             netns/self 校验, ~50µs)           │             │
  │                             SELECTED_TGIDS += at              │             │
  │ connect ─► 改写 FAKE ──►   │                                 │             │
  │ SYN(FAKE) ─ 路由 ──► TUN ──► pump ──► 重组栈 SYN 门控          │             │
  │                             ORIG_BY_PORT[port] ──► 真实dst+tgid│             │
  │                             preconnect(真实dst) 成功 ──► accept│             │
  │ TLS ClientHello ──────────► tls-mitm peek SNI                 │             │
  │ ◄─ 动态证书(LIS CA)          上游 rustls 连真实 API             │             │
  │ App 数据 ◄───────────────► 双侧转发+SSE 解析                   │             │
  │                             trace-store: sqlite(WAL) 行落库 ──► 1s 轮询 ──► SSE push
  │ 收到完整响应                LlmCall(tokens/stop/…)            │  event:call │
```

## 五、文件通道

| 文件（`~/.llm-inspector/` = `/root/.llm-inspector`） | 写者 | 读者 | 频率 |
|---|---|---|---|
| `runtime-config.json` | serve(PUT，89 号平台校验：仅 path/cmdline) | capture watcher | 保存时 |
| `runtime-config.applied.json` | watcher | serve/UI | 版本变化时 |
| `capture-status.json` | watcher | UI/运维 | 1s（claimed/passed 心跳） |
| `traces.sqlite{-wal}` / `traces.jsonl` / `samples/` / `blobs/` | 观测管线 | serve | 每 LLM 调用/采样 |
| `ca/ca.pem`(+系统信任库) | ca init；运维 update-ca-certificates | tls-mitm / at 类系统 TLS 客户端 | — |

**系统级副作用**（capture 存续期）：TUN `lis0`（169.254.0.1/MTU 65535）、
FAKE 静态路由、lis0 的 `rp_filter=0/route_localnet=1/accept_local=1`、
根 cgroup 三类挂载、两个 sched tracepoint 挂载——随进程退出全部自动回收（除 sysctl）。

## 六、运维手册（实测口径）

```bash
./llm-inspector capture --process curl        # BPF .o 同目录自动发现；RUST_LOG=info 看隧道日志
./llm-inspector serve --port 18081 --data-dir /root/.llm-inspector
bash lis-off-linux.sh                         # ⚠ 会连 serve 一起 pkill（缺陷待修）
bash scripts/deploy-linux-arm.sh              # 本地交叉编译 → 同步 → 服务器编 eBPF → 部署
tmux: lis-cap / lis-serve                     # ssh 断连不亡
验证：capture-status.json 心跳 / bpftool map dump SELECTED_TGIDS / claimed 计数
      （逐发读 claimed 文件有 1s 发布节奏伪影——批量对账为准）
```

## 七、已知问题（linux 侧，实测或评审确认）

- TLS 失败事件与 capture 进程无痕死亡的强相关（两例：at 证书拒绝、mock SAN 不匹配；
  装 CA 后 12h+ 稳定未复现，受控复现待做）
- #flows 视图无数据（`flow-status.json` 仅 mac 写——parity 缺口）
- 87 号 P1 遗留：ORIG maps 未 LRU（表满泄漏风险）、eBPF 侧无 netns 过滤（容器场景）、
  `ipv6.rs` 死代码、`lis-off-linux.sh` 误杀 serve、PUT 不拦黑名单首条
- serve 若先于 capture 启动且 traces.sqlite 为新建表，属主问题见运维手册（扩展先、serve 后）
