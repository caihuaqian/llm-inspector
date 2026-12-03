# llm-inspector-rs

面向 AI Agent 的、操作系统级透明 LLM 观测 Runtime（纯 Rust 数据面）。

在不修改 Claude / Codex / QCode 等第三方智能体配置、不注入目标进程、不 Hook 其内部函数的前提下，通过操作系统网络能力透明捕获 LLM API 通讯，完成 TLS 解密、HTTP/HTTP2/WebSocket 处理、LLM 协议解析、记录与导出。

## 架构（`docs/05-architecture-decision.md` 于任务根）

```text
入口（显式代理 Phase 1 / 透明捕获 Phase 3）→ CapturedConnection
  → tls-mitm（ClientHello/SNI/ALPN + 动态证书 + 双侧 rustls）
  → transport（hyper h1/h2 流式转发 + 入队前过滤[LLM 全量/Unknown 采样/其余只转发]）
  → llm-protocol（Anthropic / OpenAI Responses / Chat Completions）
  → trace-store（SQLite + blobs，脱敏强制，写成功才标 Complete）
```

## Crate 地图

| crate | 职责 | 工单 |
|---|---|---|
| `capture-core` | 平台无关捕获契约（CapturedConnection / CaptureBackend） | 08 ✅ 类型；15 补全 |
| `trace-model` | 观测事件 + 统一 trace 模型最小类型 | 08 ✅ 类型；14 完善 |
| `tls-mitm` | TLS 拦截 + CA + 动态证书 | 09 |
| `transport` | hyper 传输 + 流式旁路 + SSE/WS | 10-12 |
| `llm-protocol` | LLM 协议解析 + Unknown 采样 | 13 |
| `trace-store` | 存储 + 脱敏 + 完整性 | 14 |
| `export` | JSON / JSONL 导出 | 14 |
| `apps/inspector-cli` | CLI（ca/proxy/capture/list/show/export） | 随上述逐步填充 |

## 常用命令

```bash
cargo build --workspace && cargo test --workspace
cargo clippy --workspace --all-targets
./scripts/check_forbidden_deps.sh   # §7 红线断言
cargo run -- capture --process claude
```

## 红线（摘要，全文见任务根 Plan.md §7）

- 不依赖 mitmproxy_rs / hudsucker / claude-tap / 任何 Python
- 不注入、不 Hook、不 Frida/ptrace、不修改 Agent 配置或 Base URL
- CA 信任只能用户显式执行 `ca trust`，绝不静默修改系统证书
- 认证 Header（Authorization / Proxy-Authorization / x-api-key / api-key / Cookie 凭据）原始值不落盘

## 开发约定

- 文件 ≤ 800 行、函数 ≤ 200 行；简单可维护优先于花哨设计模式
- 调研文档与工单在任务根 `docs/` `todo/`（本仓库只放源码）
