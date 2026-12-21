# LIS 方言开发指南

方言是一个运行在 QuickJS 里的单文件 JavaScript 模块。Rust 根据路由选中脚本，把请求正文和响应分块交给它。脚本负责识别一轮对话的开始与结束，最终在「调用记录」里生成一行。它只能读取宿主交付的事件，不能修改、拦截或重发网络请求。

本文核对主仓 `74d18c6` 的实现。包清单版本是 `schema_version: 1`，JS 引擎在源码中叫 `v4`，插件自己的 `version` 单独演进。这三个数字各有用途。

| 想做什么 | 从哪里开始 |
| --- | --- |
| 写第一个插件、试跑一轮 | 本页的最小示例 |
| 指定域名、方法、路径，选择会话键，导入或升级 | [插件包与路由](routing.md) |
| 查看传给 JS 的每个对象、生命周期、内置方法与限制 | [Rust 调用 JS](runtime.md) |
| 查看返回消息的字段、文件、Token、父子关联与错误 | [JS 调用 Rust](emit.md) |
| 不连真实服务，重放分块、排查漏记和串话 | [测试与排障](testing.md) |

## 从一条请求到一行记录

假设内部网关接受 `POST /api/chat/stream`，请求体是下面的 JSON。

```json
{"model":"demo-1","session_id":"s-1","prompt":"你好"}
```

响应使用 SSE。下面是三个事件，中间的空行是协议的一部分。

```text
data: {"type":"text","id":"m-1","delta":"你"}

data: {"type":"text","delta":"好！"}

data: [DONE]

```

| 时点 | 宿主调用 | 脚本操作 |
| --- | --- | --- |
| 请求头到达 | Rust 查路由，选定引擎和会话键 | 这一步还没有 JS 请求回调 |
| 响应开始 | 首次使用该键时调用 `createAccumulator(handlers)`，再调用 `onRequest(ev)` | 解析 `ev.body`，发出 `call_start`，建立 Pending 记录 |
| 响应流传输中 | 零到多次 `onResponseChunk(ev)` | 缓冲半个事件，提取完整事件，把增量拼成 `你好！` |
| 读到 `[DONE]` | 仍在 `onResponseChunk` 内 | 发出相同 `callId` 的 `call_end`，更新原记录 |
| 之后再来请求 | 同一运行时会话可能复用原对象 | 重置本轮缓冲，分配新 `callId` |

这里有两个容易混淆的边界。一个网络分块可以包含半条或多条消息。一个 HTTP 请求也不必对应一轮调用，例如发送问题和接收回答可能走两条连接。**何时记一轮由插件决定。**

## 最小可运行示例

下面演示另一种更短的协议，方便直接试验。请求仍为上述 JSON，响应为 **NDJSON**，每行一个对象，最后一行为 `{"done":true}`。若要处理上面的 SSE，请直接使用仓库的 [example-sse.js](../../dialects/example-sse.js) 和 [配套清单](../../dialects/example-sse.manifest.json)。

在仓库的 `dialects/` 目录下保存以下两个文件。示例仅处理同一连接上串行的问答，约定 ID 在服务内唯一，且只接收小型文本响应。

### demo-lines.manifest.json

```json
{
  "schema_version": 1,
  "id": "demo-lines",
  "name": "示例问答",
  "version": "1.0.0",
  "entry": "index.js",
  "route": {
    "match": {
      "hosts": ["chat.example.invalid"],
      "methods": ["POST"],
      "path": "/api/chat/lines"
    },
    "conversation_key": "flow",
    "provider": "demo-lines",
    "source": "chat.example.invalid"
  }
}
```

### demo-lines.js

```js
export function createAccumulator(handlers) {
  let seq = 0;
  let turn = null;
  const send = obj => handlers.emit(JSON.stringify(obj));

  function finish(ts, stopReason) {
    if (!turn) return;
    const { callId, text, responseRef } = turn;
    turn = null;
    send({ type: "call_end", callId, tsEnd: ts, text, responseRef, stopReason });
  }

  function readLine(line, ts) {
    if (!turn || !line.trim()) return;
    let msg;
    try { msg = JSON.parse(line); }
    catch { send({ type: "error" }); return; }
    if (!msg || typeof msg !== "object") return;
    if (typeof msg.id === "string" && msg.id) turn.responseRef = "demo:" + msg.id;
    if (typeof msg.delta === "string") turn.text += msg.delta;
    if (msg.done === true) finish(ts, "done");
  }

  function flush(ts, reason) {
    if (!turn) return;
    // 末行可能没有换行符，若已结案，第二次 finish 会直接返回。
    readLine(turn.tail, ts);
    finish(ts, reason);
  }

  return {
    onRequest(ev) {
      let req;
      try { req = JSON.parse(ev.body); } catch { return; }
      if (ev.method !== "POST" || typeof req?.prompt !== "string" || !req.prompt.trim()) return;
      flush(ev.ts, "superseded");
      const callId = "line-" + (++seq);
      const ok = send({
        type: "call_start", callId, tsStart: ev.ts, flowId: ev.flowId,
        model: req.model, prompts: [req.prompt],
        sessionRef: req.session_id ? "demo:" + req.session_id : undefined,
        parentResponseRef: req.parent_id ? "demo:" + req.parent_id : undefined
      });
      if (ok) turn = { callId, flow: ev.flowId, last: ev.ts, tail: "", text: "" };
    },
    onResponseChunk(ev) {
      if (!turn || turn.flow !== ev.flowId) return;
      turn.last = ev.ts;
      const lines = (turn.tail + ev.chunk).split("\n");
      turn.tail = lines.pop();
      for (const line of lines) {
        readLine(line, ev.ts);
        if (!turn) break;
      }
    },
    onFlowClose(ev) {
      if (turn?.flow === ev.flowId) flush(ev.ts, "interrupted");
    },
    onTick(ev) {
      if (turn && ev.ts - turn.last >= 60000) flush(ev.ts, "idle");
    },
    onSessionEnd(ev) { flush(ev.ts, "interrupted"); }
  };
}
```

`chat.example.invalid` 只是示例域名。先运行[离线回放](testing.md)，再将清单改为获授权的测试网关。投入使用前按协议限制未完成行和累积回答的大小。若同一连接存在并行请求，先读[并发限制](runtime.md)，不要直接复用本例的单个 `turn`。

## 打包与验证

主仓根目录运行 `bash scripts/pack-dialects.sh`，产物为 `dist/dialects/demo-lines-1.0.0.zip`。独立方言仓从其根目录运行 `bash pack.sh`，产物在 `dist/`。打包脚本把同名 JS 改成包内入口名，源码文件不需要手动改名。

在「运行设置 → 方言插件」导入 ZIP，确认解析器已加载、路由已启用，监听目标包含联网进程。用新连接发送测试请求。预期看到一条记录，详情包含用户提问和最终回答。无需为了测试接入真实账号或打开全量录制。
