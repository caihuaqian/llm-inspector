# LLM Inspector (LIS)

**English** · [简体中文](./README.zh-CN.md)　|　[Download (GitHub)](https://github.com/caihuaqian/llm-inspector/releases) · [Mirror (Gitee)](https://gitee.com/tlaic/llm-inspector/releases) · [Quick Start](#quick-start-macos) · [Gateways & Dialects](#custom-gateways--dialect-plugins) · [How It Works](#how-it-works) · [Privacy & Uninstall](#privacy--uninstall) · [Changelog](./CHANGELOG.en.md)

![LLM Inspector · OS-level transparent observability for LLM calls](./docs/images/readme-banner-en.png)

**LLM Inspector (`LIS`, *织语 · LLM Inspector*) captures LLM calls transparently at the OS level — inspect CLI coding agents, IDEs, and web AI chats in one local view.**

Select the process making requests (`claude`, `codex`, an IDE, or a browser) to inspect real system prompts, tool definitions, thinking traces, tool results, and cache hit rates — **without changing base URLs, configuring app proxies, integrating SDKs, or installing browser extensions**. All data stays locally under `~/.llm-inspector/`.

> **Platform Support**: **macOS 12+** (Apple Silicon & Intel, current release) · [Linux eBPF](./docs/04-runtime-linux.md) (ARM64 experimental) · [Windows](./docs/05-runtime-windows.md) (planned)

---

## How Does It Differ from Existing Tools?

| Common Approach (Examples) | Typical Limitations | **LLM Inspector's Approach** |
| --- | --- | --- |
| **SDK instrumentation / Gateway URL swap**<br>(Langfuse, LiteLLM, etc.) | Requires code changes or overriding Base URLs; closed CLI agents and IDEs with hardcoded endpoints cannot connect | **OS-level per-process transparent capture** (macOS NetworkExtension) — zero app reconfiguration, original endpoints preserved |
| **Explicit proxy / Wrapper launcher**<br>([claude-tap](https://github.com/liaohch3/claude-tap), [ccglass](https://github.com/jianshuo/ccglass), [mitmproxy](https://docs.mitmproxy.org/stable/concepts/modes/#local-capture)) | Requires wrapping every launch command or relying on `HTTP_PROXY`; strict certificate-pinned sidecar APIs break easily | **Per-process routing + auto circuit-breaker bypass + Node CA compatibility** — non-target processes and pinned endpoints pass straight through |
| **Local session files / Browser extensions**<br>([Tacket](https://github.com/maddiedreese/tacket), etc.) | Local transcripts miss actual wire system prompts, tool schemas, and cache metrics; web capture requires browser extensions | **Reconstructs real wire payloads + hot-swappable [JS dialect plugins](#custom-gateways--dialect-plugins)** — view API calls and ChatGPT / Gemini web chats side by side |
| **Linux eBPF kernel probes**<br>([AgentSight](https://github.com/eunomia-bpf/agentsight)) | Linux-only and dependent on target TLS library layout | **Native to macOS desktop & terminal workflows**, with **Blob + Delta deduplication** for 100-turn agent loops |

https://github.com/user-attachments/assets/f10527a4-77d2-4d74-a191-df2f860b3519

*Live capture across ChatGPT Web (JS dialect), a terminal CLI agent, and an Electron desktop app — inspecting injected `<system-reminder>` tags and hidden thinking traces in one unified list.*

<details>
<summary>View static UI screenshots & Example #36 (Tool command → Failed assertion → Model diagnosis)</summary>

![Calls from Codex, Claude Code, ChatGPT Web, and Gemini Web in the same local view](./docs/images/overview-en.png)

The coding agent ran `cargo test --test cart`. In the next turn, the tool result returned the failing assertion (expected shipping `$0`, charged `$5`). In the detail drawer, filter by `System / User / Tool Call / Tool Result / Thinking` or search `cart.rs` across the loaded chain.

![Call detail drawer showing test command, assertion failure, and model explanation](./docs/images/calls-en.png)

</details>

---

## Quick Start (macOS)

1. **Install**: Download the `.dmg` for your Mac (`arm64` for Apple Silicon, `x86_64` for Intel) from [GitHub Releases](https://github.com/caihuaqian/llm-inspector/releases) (or [Gitee Releases](https://gitee.com/tlaic/llm-inspector/releases)), drag `LLM-Inspector.app` into **`/Applications`**, and launch it from there.
2. **Approve transparent capture**: Allow the **Network Extension** and **local transparent proxy (VPN) configuration** when macOS prompts (used strictly for local per-process routing; target service addresses do not change).
3. **Trust the local Root CA**: In **Settings → Root CA & Runtime Trust**, turn on **System Root CA (Login Keychain)** (review [Privacy & Uninstall](#privacy--uninstall) first).
   - *Electron / Node desktop apps (Cursor, WorkBuddy, VS Code, etc.)*: If an app ignores the macOS keychain, also turn on **Node / Electron desktop compatibility (`NODE_EXTRA_CA_CERTS`)** right below and restart that app once.
4. **Add capture targets**: In **Settings → Capture Targets**, add the executable making requests (e.g., `codex`) and click **Save & apply** (an empty list captures nothing; existing connections take effect on reconnect or app restart).

---

## Custom Gateways & Dialect Plugins

[Dialect developer guide (Chinese)](./docs/dialects/README.md) · [JS callbacks](./docs/dialects/runtime.md) · [Output schema](./docs/dialects/emit.md) · [Offline tests](./docs/dialects/testing.md)

Standard APIs (**Anthropic Messages**, **OpenAI Responses incl. WebSocket**, **OpenAI Chat Completions**, and **Google Gemini**) work out of the box. For custom internal LLM gateways or non-standard streaming endpoints, LIS loads standalone **JavaScript dialect packages (`.zip`)** inside a sandboxed QuickJS runtime — add or update parsers without rebuilding LIS.

![A dialect zip contains manifest.json and index.js, validated and loaded at runtime](./docs/images/dialect-plugin-en.png)

Official releases ship zero site-specific web parsers. To build or load a dialect plugin:

1. Use [`dialects/example-sse.manifest.json`](./dialects/example-sse.manifest.json) and [`dialects/example-sse.js`](./dialects/example-sse.js) as a template (or obtain an external `.zip` dialect package), and pack it with:
   ```bash
   bash scripts/pack-dialects.sh   # outputs dist/dialects/<id>-<version>.zip
   ```
2. In **Settings → Dialects**, click **Import dialect (.zip)**. You can inspect source code, edit matched hosts/paths, toggle, or hot-upgrade each plugin at any time.
3. Add the target client or browser networking process to **Capture Targets** and save. New conversations will appear alongside CLI and IDE calls (token counts display `0` or `—` when omitted by the upstream endpoint).

---

## How It Works

![From target processes through macOS NetworkExtension to the local Rust engine and storage](./docs/images/how-it-works-en.png)

- **Per-process interception**: [macOS NetworkExtension](./docs/03-runtime-macos.md) matches connections by process name, path regex, or PID. Non-target apps bypass untouched, with zero code injection.
- **Full-protocol streaming inspection**: Terminates TLS locally while forwarding in real time across HTTP/1.1, HTTP/2, SSE, WebSocket, and upstream HTTP CONNECT / SOCKS5 [proxy chains](./docs/06-proxy-chain-capture-insertion.md). Certificate-pinned hosts automatically trip into blind-tunnel bypass so apps don't break.
- **Incremental deduplication for long sessions**: Message bodies are content-addressed via normalized hashes (**Blob dedup**), and multi-turn shared prefixes store only newly appended IDs in `delta` linked to the parent call — keeping 100-turn agent sessions compact on disk (see [Observation & Storage Pipeline](./docs/02-observation-pipeline.md)).

---

## Troubleshooting

| Symptom | What to Check |
| --- | --- |
| **Target process missing in `Flows`** | Confirm **Pause Observation** is off in the menu bar, the system extension is approved, and the rule matches the actual networking subprocess name or path. |
| **Connections appear, no plaintext** | Verify the target runtime trusts the local Root CA (restart Node / Electron apps after enabling compatibility), and check whether the host hit **TLS Bypass** or auto circuit-breaking. |
| **Requests captured, no structured chat** | Inspect raw payloads under **Unrecognized LLM / Unknown**, and check `routes.json` or your dialect plugin version. |

---

## Privacy & Uninstall

- **Only observe processes you are authorized to inspect**: Root CA trust applies to the current macOS user; capturing a browser may expose traffic to other sites visited by the same process.
- **100% local storage**: `traces.sqlite`, `blobs/`, and the local CA private key live under `~/.llm-inspector/` with zero cloud telemetry. Captures may contain source code, prompts, auth headers, or cookies; use CLI `export --redact` and review manually before sharing. Setting **Unknown Traffic Logging** to `NONE` disables unknown traffic sampling only — recognized LLM calls are still recorded.
- **Pause & uninstall**: Choose **Pause Observation** from the menu bar to stop temporarily. Before uninstalling, disable **Node compatibility** and **System Root CA** in **Settings** (and remove any manual shell exports), quit the app, remove the app and its system extension, and delete `~/.llm-inspector/` once you no longer need your history.

---

## Build from Source

Requires Rust, Node.js / npm, and Xcode command-line tools. Build scripts run Cargo in offline mode by default, so fetch dependencies for both workspaces first:

```bash
npm --prefix ui ci
cargo fetch && cargo fetch --manifest-path ui/src-tauri/Cargo.toml
cargo test -p llm-inspector-llm-protocol -p llm-inspector-dialect-js -p llm-inspector-runtime-config
npm --prefix ui run build
bash macos-app/build.sh
```

Produces an ad-hoc signed bundle by default; configure Developer ID signing and notarization via `SIGN_IDENTITY` and `LIS_PROFILES_DIR` (see [macos-app/build.sh](./macos-app/build.sh)). Further reading: [Architecture & Modules](./docs/01-architecture-modules.md) · [Observation & Storage Pipeline](./docs/02-observation-pipeline.md) · [Proxy Chain Insertion](./docs/06-proxy-chain-capture-insertion.md). Contributions of new dialects under [dialects/](./dialects/) and minimal reproducible bug reports (without real credentials or private traffic) are welcome.
