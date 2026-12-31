# Changelog

[Back to README](./README.md) · [中文](./CHANGELOG.md) · [GitHub Releases](https://github.com/caihuaqian/llm-inspector/releases) · [Gitee Releases](https://gitee.com/tlaic/llm-inspector/releases)

## 0.33.2

### Added & Improved

- **Full-Sequence Side-by-Side Turn Alignment & Inline Highlighted Block Diff (`#analytics` / `L2`)**:
  - Added `GET /api/analytics/call-sequence/<id>` to materialize full `#0..end` request and response block summaries (with automatic Base64 scrubbing) and extended `GET /api/analytics/cache-diff/<id>?against=<left_id>` with explicit left-turn baseline matching and diff-centered previews;
  - Replaced raw storage-`delta` side-by-side digests with deterministic `content_id` LCS sequence alignment across full materialized turns (highlighting modified, removed, added, and index-shifted blocks with `From First Diff / Full Sequence / Diffs + Responses Only` view modes);
  - Added a synchronized side-by-side line & inline character diff viewer with automatic unchanged-line folding and instant `tl_` tool-array addition/removal/modification summaries.
- **Plain-Language Time Breakdown (API / Local Tool / User Idle)**:
  - Replaced wall-clock jargon with **Active Work** (`Model API + Local Tool`) as the primary metric alongside total span, using zero-threshold protocol invariants (`stop_reason` + `has_user_turn`) to separate **Local Tool** execution from **User Idle** pauses.
- **Relative Asset Base & Runtime API Override**: Enabled `base: './'` in Vite builds and `window.__LIS_API_BASE__` runtime override support for subpath static hosting and reverse-proxy bridges.

## 0.33.1

### Added

- **Read-Only Query & Session Analytics Agent Skill (`skills/llm-inspector/`)**:
  - Zero-dependency Node.js 22+ CLI and importable ESM library (`scripts/lis-query.mjs` + `lis-query.d.ts`), running cross-platform without `npm install` and supporting symlink mounting into agent skill directories;
  - Connects directly to `127.0.0.1:8642` via `node:http` (bypassing `HTTP_PROXY` automatically with valid `Host` headers) and falls back seamlessly to read-only `node:sqlite` (`readOnly: true`) when `:8642` is offline;
  - Provides `status`, `sessions`, `session <id>` (PID-blind trunk, `↳` subagent trees, `⚙️` sidecars, `⑂` forks, and `🗜️` compactions), `anatomy <id | from..to>` (full materialized prompt heavy-blob anatomy paired back to `tc_` file paths, or slice delta byte breakdown), `cache-diff <id>`, `calls`, `call <id> [--chain]`, `blob <cid>`, and `stats`, automatically folding multi-MB `inlineData` Base64 payloads to protect querying agents' context windows.

## 0.33.0

### Added

- **Session Topology & Slice Analytics Workbench (`#analytics`)**:
  - Full-width 3-section layout: unified top filter bar (`Day / Week / Month / Year` date picker synced with `#calls`/`#stats` plus `#ID` range slice, multi-process/model filters, full-text prompt/tag search, sorting, and quick-filter pills), compact always-visible session list, and a viewport-sticky Active Session Anchor bar on scroll;
  - Multi-row selection (`Shift+Click` range select) in `#calls` with one-click **"Analyze Slice ➔"** jump into `#analytics`;
  - Dual-axis Context Water-Level & Cache Hit SVG chart (horizontal drag brush, auto-flipping non-obstructing hover tooltip, `Epoch` and `Q1..Qn` user-prompt phase pills), 5-card KPI row, pinned Slice A/B comparison table, Compacting Economics breakdown, and one-click Markdown report copy;
  - Turn & Prompt Timeline table (with tabs for `0% Cache / Cliffs`, `User Prompts`, `⑂ Forks / /btw`, `⚙️ Sidecars`, and `Compacts`) plus inline single-turn and side-by-side two-turn Q&A digest & prefix-block diff inspector;
  - Local session pinning, custom titles, and multi-tag persistence (`~/.llm-inspector/session-annotations.json`), with `Last Q / First Q` auto-naming toggle and short/noise session folding.
- **PID-Blind Deterministic Session & Subagent Topology Engine**:
  - Zero `PID + time-window` heuristics: builds chains purely from content-addressed prefix links (detaching framework boilerplate headers, vetoing conflicting `session_ref` mounts, and stitching dynamic-`sy_` hosts via exact `first_ur_id` SHA-256) and explicit `session_ref`;
  - Exact 24-char unique non-path output anchor matching (`FNV-1a` indexed, separating response outputs from user-prompt quotes) reconstructs multi-epoch compactions (`Epoch 1..N`), cross-turn/cross-process `↳ Subagent` child session trees (with tree switcher and `∑` full-tree token rollup), and `⚙️ Sidecar` helper calls;
  - Iterative multi-epoch trunk backtracking preserves all historical epochs while peeling `≤2`-turn dead-end leaves into `⑂ /btw` or retry branches.
- **Read-Only Analytics Indexes, Delta Blob Byte Anatomy & Cache-Cliff Diff (`L2`)**:
  - Added idempotent secondary indexes plus `/api/analytics/nodes`, `/api/analytics/facets`, `/api/analytics/slice-anatomy` (`sy_/tl_/ur_/tc_/tr_/th_/rw_` delta vs inherited byte breakdown and top heavy block previews), `/api/analytics/cache-diff/<id>` (pinpointing first mutated prefix block, >5m TTL expiry, or model switch), and `/api/content-blob/<cid>`.
- **Streaming TTFT, Thinking Latency, Output TPS & Connection Health (`L3`)**:
  - Idempotent SQLite `calls` schema expansion (`ttft_ms`, `first_output_ms`, `abort_source`, `conn_reused`, `connect_ms`, `wire_req_bytes`, `wire_resp_bytes`) with zero-downtime migration on existing databases;
  - `O(1)` chunk timestamp markers on the forwarding path reconstruct TTFT, thinking duration, and output TPS at finalization across all 4 built-in protocols and v4 dialects, alongside abort attribution (`client_abort` / `upstream_error` / `timeout`) and L3 badges in the call detail drawer.

### Fixed

- **Windows capture borrow fix**: Copied `inc.dst` before `tokio::select!` in `crates/capture-windows` to resolve a borrow conflict on Windows builds.

## 0.32.0

### Added

- **Binary Connect / Protobuf bidirectional stream support for JS dialects**:
  - Independently detects binary `Content-Type` (`connect+proto`, `connect+json`, `proto`/`protobuf`/`x-protobuf`, `grpc*`, `octet-stream`) on request and response headers and passes payloads to JS dialects with lossless Latin-1 byte fidelity;
  - Adds HTTP upstream streaming via `RequestChunk` (with `fin` half-close signal) and optional JS callback `onRequestChunk({ ts, flowId, reqSeq, chunk, fin })`, pre-warming `dialect_req_dec` at `ResponseStart` for HTTP-level gzip bidirectional streams;
  - Propagates `reqSeq` on `onRequest` / `onResponseChunk` and adds optional `onRequestComplete({ ts, flowId, reqSeq, flowEnd })` for HTTP/2-multiplexed RPCs without query session keys;
  - Exposes `Lis.zstd()` in QuickJS (Latin-1 roundtrip, 32 MiB output cap) with `connect_binary_replay` integration tests.
- **Adaptive `FdBudget`, family-isolated pending slots, lazy `socketpair`, and SYN abort**: Raises `RLIMIT_NOFILE` at startup and isolates IPv4/IPv6 pending connect quotas; defers macOS `socketpair` allocation until upstream `ACCEPTED`; switches Linux `preconnect` to concurrent tasks to eliminate HOL blocking; aborts gated upstream connects immediately when clients send `RST`/`FIN`/`SocketClose`.
- **Non-SSE JSON responses across all 4 standard protocols**: Added non-streaming JSON parsing for Anthropic, OpenAI Chat, OpenAI Responses, and Gemini.
- **Launch script `--detach` mode**: `scripts/lis-up.sh --detach` launches the local macOS app detached under `launchd`.

### Fixed

- **Emit final sample snapshots for dialect flows in `FULL` mode**: Fixed mutually skipping early returns in `full_mode_snapshot` and `finish`.
- **Gemini envelope metadata**: Stripped inner request payload from Gemini envelope metadata.

## 0.31.0

### Added

- **Native Windows 10/11 (x64) support**: Added WinDivert 2.2.2 + `smoltcp` user-space TCP reassembly for per-process transparent capture (compatible with Win11 HVCI), plus NSIS installer (`setup.exe`) and portable zip (`portable.zip`) packaging scripts under `windows-app/`.
- **Antigravity desktop support in Windows `+agy` preset**: Clicking `+agy` in Settings on Windows now adds both `agy` CLI and path-scoped rules for Antigravity Desktop (`Antigravity.exe` and `resources\bin\language_server.exe`), skipping existing or excluded rules (PR #1).
- **Unified `#calls` / `#stats` top bar with week scope**: Shared filter bar and usage summary cards across Calls and Usage views, including a new "This Week" range.
- **Dialect developer guide & neutral template**: Replaced site-specific web dialects in the main repository with the neutral `dialects/example-sse` template and added the dialect developer documentation under `docs/dialects/`.

### Fixed

- **Preserved TCP write order when send buffer fills**: Updated `crates/tcp-reassembly` to track `send_offset` on the queue head and update backpressure byte counts under the same lock, preventing chunk reordering when the 64 KiB send buffer fills up, with regression tests (PR #1).
- **macOS transparent proxy tunnel watchdog**: Improved anomaly detection and recovery resilience.

## 0.30.8

### Added

- **Bilingual UI (`zh-CN` / `en-US`)**: Integrated `i18next` across Calls, Call Details, Usage, Flows, and Settings. Switch instantly via the `中文 / EN` toggle in the sidebar, with persisted preference and synchronized Ant Design / date locales.
- **Bilingual documentation & comparison**: Streamlined English `README.md` and Chinese `README.zh-CN.md`, added `CHANGELOG.en.md` and bilingual architecture diagrams, and highlighted how LIS differs from existing observability approaches.

## 0.30.7

### Upgrade notes

**ChatGPT Web and Gemini Web parsers now ship as separate plugins.** After upgrading from 0.30.6, check **Settings → Dialects** to make sure the plugins you use are installed and enabled. [Import any missing dialects](./README.md#web-chats--dialect-plugins). If you only use standard LLM APIs, you don’t need plugins.

### Added

- Import dialects, inspect their source, enable or disable them, and upgrade or uninstall them in **Settings**. Upgrading a dialect preserves its custom hosts and enabled state.
- **Root CA & Runtime Trust** shows the local CA fingerprint and lets you manage trust in the login keychain. If you enable **Node / Electron desktop compatibility**, restart the target app for the change to take effect.

### Fixed

- Fixed a classification error that caused some web requests to appear as OpenAI Chat Completions calls and stay in the Pending state.
- Improved continuity across Anthropic conversation turns. LIS now reuses identical content when `cache_control` breakpoints move between turns, reducing gaps in tool call history.

## 0.30.6 · First public release

- Released installers for Apple Silicon and Intel Macs running macOS 12 or later. Choose capture targets by executable name, path, or PID.
- Added support for Anthropic Messages, OpenAI Responses, OpenAI Chat Completions, and Gemini, with built-in parsers for ChatGPT Web and Gemini Web.
- View earlier turns, tool calls, streaming responses, and active connections. Track call counts, token usage, and cache hit rates by time, model, or protocol.
