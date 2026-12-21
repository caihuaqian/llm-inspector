# Changelog

[Back to README](./README.md) · [中文](./CHANGELOG.md) · [GitHub Releases](https://github.com/caihuaqian/llm-inspector/releases) · [Gitee Releases](https://gitee.com/tlaic/llm-inspector/releases)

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
