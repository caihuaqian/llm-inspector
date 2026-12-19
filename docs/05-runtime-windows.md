# 05 · 运行时分析 · Windows（规划——❌ 未实现）

> 85 号 P2 占位文档。**当前没有任何 Windows 代码**；本文记录已预留的接缝与候选方案，
> 供立项时评审。模块归属见 [01](01-architecture-modules.md)，公共观测管线见 [02](02-observation-pipeline.md)。

## 一、已预留的接缝（现存代码里 Windows 的落点）

| 接缝 | 现状 |
|---|---|
| `inspector-api` PUT 平台校验 | `platform_mode_error` 对非 linux 平台沿用 mac 三模式（name/path/pid，拒 cmdline） |
| `GET /api/runtime-config` | `platform: std::env::consts::OS` 编译期定值 → `"windows"` 已可下发 |
| UI | `platform === 'windows'` 未显式分支，回退 mac 呈现（三模式+桌面文案） |
| `capture-core` | `CaptureBackend` trait 天然可挂第三实现 |
| `apps/inspector-cli` | `--bpf-obj` 等 linux 参数已 cfg 门；Windows 子命令骨架需新增 |
| 规则引擎/存储/协议/MITM/serve | 100% 公共，零改动可用 |

## 二、候选捕获原语（方案未定，仅记录候选与先例）

| 候选 | 思路 | 先例 | 风险 |
|---|---|---|---|
| **A. WFP ALE connect 重定向** | callout 驱动在 ALE_CONNECT 层把选中进程的 connect 重定向到本机代理端口（用户态接收），对标 linux 的 connect 改写 | mitmproxy_rs windows 端（WFP 注入） | 驱动签名（EV+HLK）、进程归属要靠 WFP 自带 pid |
| **B. WinTUN + 分流** | 路由 FAKE 网段进 WinTUN，复用 `tcp-reassembly` 用户态栈（crate 本身平台无关） | WireGuard 系 | 同样要驱动；进程选择需 WinAPI 快照事件化（WMI Win32_ProcessStartTrace 等） |
| **C. 显式代理模式兜底** | 不做透明，恢复 Phase 1 已退役的本地显式代理监听，接进 `transport::entry` | 本仓库 Phase 1 历史 | 需恢复监听入口，且违背"目标无感知"产品语义 |

**进程身份源候选**：WMI `Win32_ProcessStartTrace`/ETW Kernel-Process provider（对标
linux 的 sched_process_exec 事件化，避免轮询竞态重演）+ WFP 层自带 process id。

## 三、规划形态（虚线=未实现）

```text
┌────────────────────── Windows（规划） ──────────────────────────────┐
│ ① serve（公共，零改动）── :8642 ──► 浏览器/Tauri(tauri.localhost)    │
│ ② capture 进程                                                      │
│     ├─ 进程身份源：ETW/WMI 事件 ──► TGID 集合（对标 proc_events）     │
│     ├─ 捕获原语：WFP ALE 重定向 或 WinTUN+tcp-reassembly ┄┄┄┄┄┄┄    │
│     └─ 观测管线（公共，零改动）                                       │
│ ③ 内核态：WFP callout 驱动（需签名）┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄    │
│ ④ 目标应用（claude.exe / curl.exe …）                               │
└─────────────────────────────────────────────────────────────────────┘
```

## 四、立项时的决策清单

1. 原语选 A/B/C（涉及是否引入签名驱动——发布链成本的主要变量）
2. 规则模式集：沿用 mac 三模式 or 对齐 linux 双模式（PUT 校验分支已就位）
3. CA 信任：`ca trust` 的 Windows 等价（certutil -addstore Root / 用户根存储）
4. 服务化：sc.exe / NSSM 对标 systemd AmbientCapabilities 的能力模型（SeAssignPrimaryToken?）
5. e2e 验收口径复刻 91 号（50/50 单发 claude + curl）
