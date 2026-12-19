# LLM Inspector

**English** · [简体中文](./README.zh-CN.md)　|　[Download for macOS](#record-your-first-call) · [Releases (Gitee)](https://gitee.com/tlaic/llm-inspector/releases) · [Changelog](./CHANGELOG.en.md) · [Privacy and permissions](#scope-privacy-and-uninstall)

**Review web chats and coding agent calls in one local view.**

What did Codex send back to the model after a test failed? Open the call to see the command, the test output, and the reply. In the same list, you can revisit new ChatGPT and Gemini web conversations as separate records.

![LLM Inspector · OS-level observability for LLM calls](./docs/images/readme-banner-en.png)

LLM Inspector (LIS) captures traffic by process. You don’t need to change the app’s base URL, configure an in-app proxy, integrate an SDK, or install a browser extension. macOS requires network extension approval and local CA trust for HTTPS inspection. Starting with 0.30.7, install web chat plugins **in LIS**.

[Record your first call](#record-your-first-call) · [Web chat dialects](#web-chat-dialects) · [How it works](#how-it-works) · [Troubleshooting](#troubleshooting) · [Build from source](#build-from-source)

## What can I inspect?

![Calls from Codex, Claude Code, ChatGPT Web, and Gemini Web in the same local view](./docs/images/overview-en.png)

*Development UI with sample data. The web examples use dialects. Each row represents a separate call.*

| Start with | What to look for |
| --- | --- |
| [Claude Code, Codex, or an IDE](#record-your-first-call) | In **Calls**, open a request. Filter by system instructions, user messages, tool definitions, or results. Search the loaded context for a filename. |
| [ChatGPT Web or Gemini Web](#web-chat-dialects) | Start a new chat and ask a follow-up. Check that both turns appear in the conversation. |
| A spike in token usage | In **Usage**, group by model or protocol. Open the calls behind a peak and compare input, output, and cache reads. |

<details>
<summary>Open example call #36 · Why did the free shipping test fail?</summary>

The agent ran <code>cargo test --test cart</code>. In the next model request, the tool result shows that the cart charged $5 when the test expected $0. Search for <code>cart.rs</code> to see the exact failure the model received.

![Sample call showing a test command, the failed assertion, and the model’s explanation](./docs/images/calls-en.png)

</details>

LIS sees what travels between the app and the service. It can’t show command output that stays on your machine or context added only on the server. Some web APIs omit token counts. A zero or dash may mean usage is unknown.

## Platform support

| Platform | Status |
| --- | --- |
| [macOS](./docs/03-runtime-macos.md) | **Current release** · macOS 12 or later, Apple Silicon and Intel |
| [Linux](./docs/04-runtime-linux.md) | **Experimental** · ARM64 eBPF capture available for developer testing |
| [Windows](./docs/05-runtime-windows.md) | **Planned** · No installer yet |

## Record your first call

**Choose the right files.** On [Releases (Gitee)](https://gitee.com/tlaic/llm-inspector/releases), look for a DMG under your chosen version. For 0.30.7, the DMG covers standard APIs. For web chats, also get the matching [dialect ZIP](#web-chat-dialects). The repository source ZIP is neither an installer nor a plugin.

If you only see source archives, use the previous release below or [build from source](#build-from-source).

**Previous release (0.30.6)** · [Apple Silicon](https://gitee.com/tlaic/llm-inspector/releases/download/0.30.6/LLM-Inspector-0.30.6-macos-arm64.dmg) · [Intel](https://gitee.com/tlaic/llm-inspector/releases/download/0.30.6/LLM-Inspector-0.30.6-macos-x86_64.dmg) · [SHA256SUMS](https://gitee.com/tlaic/llm-inspector/releases/download/0.30.6/SHA256SUMS). This version bundled the web parsers and predates the CA and dialect settings below. Follow its [release instructions](https://gitee.com/tlaic/llm-inspector/releases#release-0.30.6).

### First run on macOS with 0.30.7

Start with one CLI tool and a prompt that contains no sensitive information.

1. **Install the app.** Check the DMG against the SHA-256 checksum for your version. Choose `arm64` for Apple Silicon or `x86_64` for Intel. Drag `LLM-Inspector.app` into `/Applications` and launch it from there.
2. **Approve the network extension and VPN configuration** when macOS prompts you. LIS uses a local transparent proxy. The target app keeps its original service address.
3. **Allow HTTPS inspection.** Read [Scope, privacy, and uninstall](#scope-privacy-and-uninstall) first. In **Settings → Root CA & Runtime Trust**, enable **System Root CA (Login Keychain)**. This changes certificate trust for your user account.
4. **Choose a process.** In **Settings → Capture Targets**, add the executable name of the process making the request, such as `codex`. Save and apply the change. You can also match a path with a regular expression or specify a PID. An empty list captures no new connections.
5. **Verify the result.** Have the app open a fresh connection and send “Reply OK only”. In **Calls**, open the new LLM call and check the process, model, request, and reply.

You can change capture rules while LIS is running. Existing direct connections stay direct. If the app keeps reusing one, reopen the app and try again.

Some Node and Electron apps use their own certificate stores. If needed, enable **Node / Electron desktop compatibility** and restart the target app. For Node tools in a terminal, follow the instructions in the same panel to set `NODE_EXTRA_CA_CERTS`.

## Web chat dialects

**Standard APIs work out of the box.** ChatGPT Web and Gemini Web use their own message formats. Starting with 0.30.7, each needs a separate parser plugin, called a *dialect*.

![A dialect zip contains manifest.json and index.js. LIS validates the package and loads it at runtime.](./docs/images/dialect-plugin-en.png)

1. Get `web-chatgpt-*.zip` or `web-gemini-*.zip` from a trusted source, or build the [examples](./dialects/) with the command below.
2. In **Settings → Dialects**, import the zip file. Check that the dialect is enabled and that its host and path match the site.
3. Add the browser process that handles network requests to **Capture Targets** and save. Start a new web chat, ask a follow-up, and check both turns in **Calls**. LIS does not import past chats.

To build both example packages, run this command from the repository root with Python 3 installed.

```bash
bash scripts/pack-dialects.sh
# Output directory: dist/dialects/
```

Each package contains matching rules in `manifest.json` and a parser in `index.js`. In **Dialects**, you can inspect the source, edit hosts and paths, and enable, disable, or upgrade a plugin. Changes to a site’s API may require a plugin update.

## How it works

![On macOS, NetworkExtension routes selected connections to the local Rust engine for parsing and storage.](./docs/images/how-it-works-en.png)

- **Select connections by process.** On macOS, NetworkExtension matches and forwards traffic to the Rust engine in the desktop app. The app runs as your regular user. LIS injects no code into the target process.
- **Parse traffic as it flows.** For connections marked for inspection, LIS terminates TLS locally and opens a separate connection upstream. It supports HTTP/1.1, HTTP/2, SSE, and WebSocket, including connections through HTTP CONNECT and SOCKS5 proxies.
- **Turn messages into calls.** Built-in parsers cover Anthropic Messages, OpenAI Responses (including WebSocket), OpenAI Chat Completions, and Gemini. Dialects handle custom protocols.
- **Reuse repeated content.** Requests often include the same conversation history. LIS reuses stored content and reconstructs earlier turns when you open a call. If an app compresses or rewrites its context, LIS may lose the link between calls it matched by their shared message prefix.

Input tokens include both uncached tokens and cache reads. The cache hit rate is the share of input tokens read from cache.

## Troubleshooting

| Symptom | What to check |
| --- | --- |
| The target process is missing from **Flows** | Check that observation is running, macOS has approved the extension, and the rule matches the process making the connection. Executable names must match exactly. Browsers may use a child process. |
| A connection appears, but there’s no plaintext | Check whether the target runtime trusts the local CA. In **TLS Bypass**, look for a matching rule or a temporary bypass after the client rejected a certificate. |
| A request appears, but there’s no structured conversation | Check **Unrecognized LLM**, the protocol routes, and the dialect version. Depending on your logging settings, **Unknown** may contain samples of other traffic. |

## Scope, privacy, and uninstall

**Inspect only processes you’re authorized to monitor.** Trusting a root CA affects more than the processes in **Capture Targets**. Capturing a browser process can also expose traffic from other sites that use it.

- The target app continues to communicate with its original service. By default, LIS stores records, settings, and the local CA under `~/.llm-inspector/`, including `traces.sqlite` and `blobs/`. Protect the entire directory, especially the CA private key.
- Records can contain source code, prompts, authentication headers, and cookies. The CLI’s `export --redact` masks some authentication headers. Review bodies and attachments before sharing them.
- **Unknown Traffic Logging** offers `NONE`, `SAMPLE` (monthly sampling by category), and `FULL` (record all matching traffic for debugging). **`NONE` disables logging only for unknown traffic.** LIS still saves recognized LLM calls. You can restrict `FULL` to a single host.

### Pause and revoke authorization

To stop temporarily, choose **Pause Observation** from the menu bar.

To uninstall, first turn off **Node / Electron desktop compatibility** and **System Root CA (Login Keychain)** in **Settings** if you enabled them through LIS. Remove any environment variables you added for LIS in your shell, then quit the app. Follow the macOS prompts to remove the app and its network extension. To erase local history, delete the data directory separately once you’re sure you no longer need its contents.

## Which tool fits my task?

| Task | Where to start |
| --- | --- |
| Review browser conversations alongside coding agent API calls on a Mac | LLM Inspector with [web chat dialects](#web-chat-dialects) |
| Inspect coding agent API traces in a local viewer | [claude-tap](https://github.com/liaohch3/claude-tap) |
| Follow a CLI session through a local proxy and web dashboard | [ccglass](https://github.com/jianshuo/ccglass) |
| Investigate agent activity at the Linux system level with eBPF | [AgentSight](https://github.com/eunomia-bpf/agentsight) |
| Inspect general HTTP traffic from local applications | [mitmproxy Local Capture](https://docs.mitmproxy.org/stable/concepts/modes/#local-capture) |

## Build from source

Install Rust, Node.js, and npm. The macOS app also requires the Xcode toolchain. The build script runs Cargo offline, so fetch dependencies for both workspaces before the first build.

```bash
npm --prefix ui ci
cargo fetch
cargo fetch --manifest-path ui/src-tauri/Cargo.toml
cargo test -p llm-inspector-llm-protocol -p llm-inspector-dialect-js -p llm-inspector-runtime-config
npm --prefix ui run build
bash macos-app/build.sh
```

The default build uses ad hoc signing. Loading the system extension requires appropriate signing credentials and entitlements. For distribution builds, set `SIGN_IDENTITY` to your signing identity and `LIS_PROFILES_DIR` to the directory containing your provisioning profiles. See the [build script](./macos-app/build.sh) for details.

Further reading (in Chinese) · [Module map](./docs/01-architecture-modules.md) · [Observation and storage pipeline](./docs/02-observation-pipeline.md) · [Proxy chains](./docs/06-proxy-chain-capture-insertion.md)

## Contributing

To support a new site, start with the [example dialects](./dialects/). For compatibility issues, include the app and OS versions, protocol, steps to reproduce, and expected behavior. Use a minimal synthetic example. Keep private conversations, credentials, and raw traffic out of public reports.
