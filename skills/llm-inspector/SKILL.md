---
name: llm-inspector
description: >-
  查询与分析本机 LLM Inspector（LIS）捕获的大模型调用记录、多轮对话链、无进程耦合（PID-Blind）会话拓扑（主会话 / Subagent 子会话树 / 旁路 Sidecar / 分叉 /btw / 上下文压缩 Compacting）、选段与单轮巨型 Blob 体积解剖、缓存归零首变块 Diff 及 L3 流式指标（TTFT / 思考耗时 / 吐字 TPS / 连接健康度）。当用户或智能体需要排查本机某次或某段 LLM 调用、定位上下文膨胀与多模态大文件残留、分析缓存未命中根因、梳理主子会话与旁路分支情况或统计模型 Token 账单时使用。
---

# LLM Inspector 本机只读查询与会话分析 Skill

本 Skill 让智能体通过**零外部依赖的 Node.js 22+ 脚本**（兼容各类智能体框架内置 Node 22 及任意 Node 22/24 环境）只读检索并深度分析本机 `LLM Inspector`（默认 `http://127.0.0.1:8642`，数据目录 `~/.llm-inspector/`）捕获的大模型流量。

- **主执行脚本**：[scripts/lis-query.mjs](./scripts/lis-query.mjs)（配套类型声明 [scripts/lis-query.d.ts](./scripts/lis-query.d.ts)）
- **完整接口与存储字典**（按需查阅）：[references/api-and-storage.md](./references/api-and-storage.md)

---

## 一、核心守则（执行前必读）

1. **严格只读**：严禁修改、删除 `~/.llm-inspector/traces.sqlite`、`blobs/`、`ca/`，或擅自调用管理面写接口（除非用户明确要求调整捕获目标）。
2. **优先使用内置 Node 22 脚本**：`scripts/lis-query.mjs` 使用 `node:http` 直连 `127.0.0.1:8642`（天然绕过环境变量 `HTTP_PROXY` 避免 `502`，自动携带合法 `Host` 头避免 `403`）；当 `:8642` 服务未启动时，脚本会自动尝试通过 Node 22 内置 `node:sqlite`（`readOnly: true`）离线只读降级查询。
3. **防巨型多模态 Base64 撑爆上下文**：单条 `tr_` / `ur_` 内容块可能内嵌数 MB 的图片/视频 Base64（`inlineData`）。`lis-query.mjs` 默认会自动折叠长 Base64 字符串并报告原始字节体积，**切勿盲目用 `cat` 或不带截断的 `curl` 直接打印整个 `blobs/` 文件**。

---

## 二、高频诊断命令速查（设 `<SKILL_DIR>` 为本目录路径）

所有子命令均支持追加 `--json` 输出结构化 JSON，支持 `--api http://127.0.0.1:8642` 或 `--data-dir ~/.llm-inspector`。

### 1. 探测宿主在线状态与已捕获进程概况
```bash
node <SKILL_DIR>/scripts/lis-query.mjs status
```
输出 `:8642` 在线状态（或离线 SQLite 只读降级状态）、全库 `#min_id..#max_id` 范围及各被捕获进程的调用计数与最近活跃时间。

### 2. 会话级拓扑总览（识别主会话、`↳子会话`、`⚙️旁路`、`⑂分叉`、`🗜️压缩`）
```bash
# 查看近 60 分钟（或 --hours 24 / --from-id 22800 --to-id 22950）识别出的所有会话拓扑
node <SKILL_DIR>/scripts/lis-query.mjs sessions --minutes 60

# 按进程名（支持简名如 agy / codex / at）、模型或提问关键词筛选会话
node <SKILL_DIR>/scripts/lis-query.mjs sessions --hours 24 --process agy --q "分析视图"
```

### 3. 围绕指定 `#ID` 做单会话深度时间线与旁路 / 分支分析
当用户问「分析一下 `#22920` 及其近 10 分钟关联调用的旁路/分支情况」时：
```bash
node <SKILL_DIR>/scripts/lis-query.mjs session 22920 --minutes 10
```
一次性输出：
- `#22920` 归属的主会话信息及窗口内逐轮主干时间线（含用户提问、输入水位、缓存命中率、`TTFT`、思考耗时、线上请求体积 `wire_req_bytes`）；
- 该会话关联的全部 **`↳ 子会话（Subagents）`**、**`⚙️ 旁路（Sidecars）`**、**`⑂ 分叉（/btw 或中断重试短枝）`** 与 **`🗜️ 上下文压缩（Compacting）`** 事件；
- 同一时间窗内并发的其他会话概览（便于核对跨进程并发或旁路归属）。

### 4. 大体积 Blob 体积解剖（定位是谁吃掉了上下文与带宽）
```bash
# 模式 A：解剖单次调用（如 #22920）完整物化请求上下文中的全部历史+当轮大 Blob！
# 自动沿存储前缀链回溯全量消息块，将 tr_ 工具返回配对回前序 tc_ 的文件路径/命令参数，识别视频/图片 Base64 体积并输出 Top 15：
node <SKILL_DIR>/scripts/lis-query.mjs anatomy 22920 --top 15

# 模式 B：解剖一段调用区间（如 22916..22920）的新增 Blob 6 类体积占比 vs 继承前缀体积：
node <SKILL_DIR>/scripts/lis-query.mjs anatomy 22916..22920 --top 15
```

### 5. 定位某轮「缓存命中率归零 / 骤降」根因（首变块 Diff）
当发现某轮 `cache_read` 突然掉到 `0` 或大幅下跌时：
```bash
node <SKILL_DIR>/scripts/lis-query.mjs cache-diff 22916
```
精准区分并展示：`prefix_mutated`（精确到第 `#idx` 块 `sy_/tl_/ur_` 发生突变及前后内容对比）、`ttl_expired`（前缀 100% 一致但距上一轮 `≥5 分钟` 缓存过期）、`model_switched`（模型切换）或 `no_parent`（会话冷启动）。

### 6. 检索调用列表、展开单轮 / 多轮对话正文与按需读单块 Blob
```bash
# 按条件列出调用明细（支持 --minutes / --from-id / --to-id / --process / --pid / --model / --q / --limit）
node <SKILL_DIR>/scripts/lis-query.mjs calls --minutes 30 --limit 30

# 查看单条调用的元数据 + 本轮问答/思考/工具摘要（加 --chain 沿前驱链回溯多轮，--max-hops 15）
node <SKILL_DIR>/scripts/lis-query.mjs call 22920
node <SKILL_DIR>/scripts/lis-query.mjs call 22920 --chain --max-hops 10

# 按需读取单个内容块（如 sy_... / ur_... / tr_... 或 64 位响应 SHA-256），自动折叠内嵌巨型 Base64
node <SKILL_DIR>/scripts/lis-query.mjs blob tr_1a4787c52b0f384b98a22131ed4dc9d471e094304448acc644c65d129894d515 --max-chars 2000

# 按模型汇总最近 N 小时 Token 账单与整体缓存命中率
node <SKILL_DIR>/scripts/lis-query.mjs stats --hours 24
```

---

## 三、典型排障作业流（Runbook）

1. **排查某条调用为什么慢 / 上下文为什么巨大**（如 `#22920`）：
   - 先跑 `session <id> --minutes 10` 看清它在主链的位置、`wire_req_bytes`、`ttft_ms` 与思考耗时（`first_output_ms - ttft_ms`）；
   - 再跑 `anatomy <id> --top 15` 直接列出它全量 Messages 里最大的 `tr_/ur_/tc_/sy_` 块及对应的 `read_file` 源文件路径或命令；
   - 如需核对具体某块文本，跑 `blob <content_id> --max-chars 3000`。
2. **排查为什么缓存命中率低 / 频繁从 0 开始**：
   - 跑 `session <id>` 找出命中率为 `0%` 或骤降的轮次 `#zero_id`；
   - 跑 `cache-diff <zero_id>` 直接查看是第 0 块 `sy_` 动态时间戳/规则变化、`tl_` 工具顺序抖动，还是闲置超过 5 分钟 TTL 过期。
3. **直接在自定义 Node 22 JS/TS 脚本中复用**：
   - `scripts/lis-query.mjs` 同时导出了 `LisClient` 与 `buildPidBlindSessions`（类型见 [scripts/lis-query.d.ts](./scripts/lis-query.d.ts)），可在其他 Node 22 脚本中直接 `import { LisClient, buildPidBlindSessions } from './scripts/lis-query.mjs'` 做二次统计分析。
