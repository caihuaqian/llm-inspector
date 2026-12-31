# LLM Inspector 本机只读 HTTP API 与存储结构参考（v0.33.0+）

- **默认服务地址**：`http://127.0.0.1:8642`（使用 `node:http` 或 `curl --noproxy '*'` 直连，`Host` 头必须为 `127.0.0.1` 或 `localhost`）
- **默认数据目录**：macOS / Linux 为 `~/.llm-inspector/`，Windows 为 `%USERPROFILE%\.llm-inspector\`

---

## 一、全量只读 HTTP 接口字典

### 1. 基础调用检索与展开

| 接口 | 说明 | 支持参数 |
| :--- | :--- | :--- |
| `GET /api/host-status` | 宿主 PID 与实际 `data_dir` | — |
| `GET /api/flow-status` | 实时拦截连接计数、配额饱和度与活跃流快照 | — |
| `GET /api/calls` | 分页列出调用记录（按 `id` 倒序，含 L3 流式字段） | `limit=1..200`（默认 `30`）、`before=<id>`、`from_ms=`、`to_ms=`、`from_id=`、`to_id=`、`pid=`、`processes=p1,p2`、`models=m1,m2`、`providers=a,b`、`q=<关键词>` |
| `GET /api/calls-count` | 统计符合筛选条件的调用总数 | 同 `/api/calls` 筛选参数 |
| `GET /api/calls/<id>` | 单条调用完整元数据（含 `request_head_json`、`delta`、`response_blob_ref`、`chain_id`、`session_ref`、`cache_read_in_input` 及 L3 列；前驱指针由 `/api/call-content/<id>` 的 `prev` 返回） | — |
| `GET /api/call-content/<id>` | 展开当轮增量 `delta` 各块正文 + 读时映射 `response_blob_ref` 回复项 + 返回前驱指针 `prev`（`row_id` / `via`） | — |
| `GET /api/content-blob/<cid>` | 读取单个带类型前缀的内容块原文（如 `sy_...`、`tr_...`） | — |
| `GET /api/blob/<64位sha256>` | 读取原始响应体 `response_blob_ref`（严格校验 64 位 hex） | — |

### 2. `0.33.0` 会话拓扑与选段分析接口（`L2`）

| 接口 | 说明 | 请求参数 / 请求体 |
| :--- | :--- | :--- |
| `GET /api/analytics/facets` | 全库 `#min_id..#max_id`、总调用数及各 `process_name` 调用计数与最近活跃时间 | 可选 `from_ms=`、`to_ms=` |
| `GET /api/analytics/nodes` | 批量拓扑薄行节点（零磁盘大 Blob 读取）：返回索引点查还原的 `prev_row_id`、`prev_via`（`chain_id` / `chain_m1` / `prefix` / `session_ref` / `first_ur_id`）、`causal_parent_id`、`causal_kind`（`compact` / `spawn` / `return`）、去噪提问 `user_preview`、`delta_counts` 及全部 L3 指标 | `limit=1..5000`（默认 `1000`）、`before=<id>` + 全部 `/api/calls` 筛选参数 |
| `POST /api/analytics/slice-anatomy` | 统计一组调用的新增 `delta` 字节构成（按 `sy_/tl_/ur_/tc_/tr_/th_/rw_` 分类）、继承祖先前缀字节数、响应体积及 Top-10 巨型新增块（含 `introduced_at_call_id` 与 160 字预览） | JSON Body：`{ "call_ids": [22916, 22917] }` 或 `{ "from_id": 22916, "to_id": 22920 }` |
| `GET /api/analytics/cache-diff/<id>` | 对比该轮与前驱（或 `?against=<left_id>` 指定基准轮）的完整物化块序列，判定缓存未命中根因：`prefix_mutated`（返回 `first_diff_index`、`block_type`、围绕首处字符差异对齐的 `before_preview` / `after_preview`）、`ttl_expired`（`gap_ms >= 300000`）、`model_switched`、`cache_miss_unmutated` 或 `no_parent` | 可选 `against=<call_id>` |
| `GET /api/analytics/call-sequence/<id>` | 物化单条调用从 `#0` 到末尾的完整请求块序列（`request_blocks`）与本轮响应块（`response_blocks`）摘要，自动折叠多模态巨型 Base64 并提取语义标题 | — |
| `GET /api/analytics/annotations` | 读取用户在 UI 中保存的会话置顶（`pinned`）、自定义名称（`label`）与标签（`tags`） | — |

### 3. 统计汇总与未识别样本接口

| 接口 | 说明 | 支持参数 |
| :--- | :--- | :--- |
| `GET /api/model-summary` | 按模型聚合调用数、输入/输出/缓存读 Tokens 及区间命中率分子分母 | `from_ms=`、`to_ms=` |
| `GET /api/stats` | 按时间桶聚合统计（`[from_ms, to_ms)` 半开区间） | `bucket=hour\|day\|week\|month`、`from_ms=`、`to_ms=`、`dim=provider\|model` |
| `GET /api/summary` | 按协议提供方汇总（缺省为全库累计） | `from_ms=`、`to_ms=` |
| `GET /api/generic-calls` | 未匹配内置标准协议但形如 LLM 请求的通用记录 | `limit=1..500` |
| `GET /api/unknown-samples` | `samples/` 目录下 `full` 档采样文件列表（最多 200 条） | — |
| `GET /api/sample-file/<name>` | 读取单个 `samples/<name>.json` 文件 | — |

---

## 二、存储模型与字段口径速查

1. **链式增量去重（`calls.delta` + `blobs/<contentId>`）**：
   - 为避免百轮长会话每轮重复落盘数十 MB 历史，`calls.delta` 仅存储相对于 `prev_id` 新增的逗号分隔 `contentId` 列表；若 `prev_id` 为 `NULL`（新链首轮或跨天/系统提示词变更后的新前缀根），则 `delta` 包含该轮完整请求上下文的所有 `contentId`。
   - 前缀含义：`sy_`（System 指令）、`tl_`（Tools 定义）、`ur_`（用户输入 / 压缩摘要）、`tc_`（模型工具调用）、`tr_`（工具执行结果，可能内嵌多模态 `inlineData` Base64）、`th_`（模型思考块）、`rs_`（模型文本回复）、`rw_`（未映射原始块）。
2. **协议归一化输入水位（`cache_read_in_input`）**：
   - 不同协议返回的 `input_tokens` 是否已包含 `cache_read` 不同（如 Gemini / OpenAI `cache_read_in_input = true`，Anthropic `cache_read_in_input = false`）。
   - 统一总输入公式：当 `cache_read_in_input == true` 时，`total_input = max(input_tokens, cache_read) + cache_write`；当 `false` 时，`total_input = input_tokens + cache_read + cache_write`。加权命中率 = `cache_read / total_input`。
3. **L3 流式与连接指标列（`0.33.0+`，历史旧记录为 `null`）**：
   - `ttft_ms`：请求发出至收到首帧任意流式 Delta（含思考或正文）的耗时；
   - `first_output_ms`：请求发出至收到首帧非思考输出（正文或工具调用）的耗时；故 **`思考阶段耗时 ≈ first_output_ms - ttft_ms`**；
   - `conn_reused` / `connect_ms`：上游 TLS 连接是否复用及新建握手耗时；
   - `wire_req_bytes` / `wire_resp_bytes`：压缩态线上真实传输字节数（排查多模态 Base64 拖慢上行带宽的关键指标）；
   - `abort_source`：非正常结束归因（`client_abort` / `upstream_error` / `timeout`）。
