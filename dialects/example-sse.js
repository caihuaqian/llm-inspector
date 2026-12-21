// LLM Inspector v4 方言插件官方教学模板（example-sse）。
//
// 本脚本不包含任何硬编码域名或路径——所有 URL 匹配条件、会话键与 provider/source 均在
// `manifest.json`（导入后写入 `~/.llm-inspector/routes.json`）中声明式配置。
//
// 示例协议约定：
//   - 请求 JSON：{ "model": "demo-1", "session_id": "s-1", "parent_id": "m-0", "prompt": "你好" }
//   - 响应 SSE ：
//       data: {"type":"thinking","delta":"先检索上下文"}
//       data: {"type":"text","id":"m-1","delta":"你好！"}
//       data: [DONE]

const IDLE_MS = 60000;

export function createAccumulator(handlers) {
  let round = null;       // { callId, flowId, tsStart }
  let buf = "";           // 跨 chunk SSE 缓冲
  let text = "";
  let thinking = "";
  let responseRef = null;
  let lastTs = 0;
  let seq = 0;

  function reset() {
    buf = "";
    text = "";
    thinking = "";
    responseRef = null;
    lastTs = 0;
  }

  function finish(ts, stopReason) {
    if (!round) return;
    handlers.emit(JSON.stringify({
      type: "call_end",
      callId: round.callId,
      tsEnd: ts,
      responseRef,
      thinking: thinking.trim(),
      text,
      stopReason,
    }));
    round = null;
    reset();
  }

  function handleBlock(block, ts) {
    const dataLines = [];
    for (const line of block.split("\n")) {
      if (line.startsWith("data:")) dataLines.push(line.slice(5).trimStart());
    }
    if (!dataLines.length) return;
    const raw = dataLines.join("\n").trim();
    if (raw === "[DONE]") return finish(ts, "done");

    let obj;
    try { obj = JSON.parse(raw); } catch {
      handlers.emit(JSON.stringify({ type: "error" }));
      return;
    }
    if (!obj || typeof obj !== "object") return;
    if (typeof obj.id === "string" && obj.id) responseRef = obj.id;
    if (obj.type === "thinking" && typeof obj.delta === "string") {
      thinking += obj.delta;
      lastTs = ts;
    } else if (obj.type === "text" && typeof obj.delta === "string") {
      text += obj.delta;
      lastTs = ts;
    } else if (obj.type === "done") {
      finish(ts, "done");
    }
  }

  function drain(ts) {
    buf = buf.replace(/\r\n/g, "\n");
    let idx;
    while ((idx = buf.indexOf("\n\n")) !== -1) {
      const block = buf.slice(0, idx);
      buf = buf.slice(idx + 2);
      if (block.trim()) handleBlock(block, ts);
      if (!round) break;
    }
  }

  return {
    onRequest(ev) {
      if (ev.method !== "POST") return;
      let body;
      try { body = JSON.parse(ev.body || "{}"); } catch { return; }
      const prompt = typeof body.prompt === "string" ? body.prompt.trim() : "";
      if (!prompt) return;

      finish(ev.ts, "superseded");
      reset();
      round = { callId: `ex-${++seq}`, flowId: ev.flowId, tsStart: ev.ts };
      handlers.emit(JSON.stringify({
        type: "call_start",
        callId: round.callId,
        tsStart: ev.ts,
        flowId: ev.flowId,
        model: typeof body.model === "string" ? body.model : "",
        prompts: [prompt],
        ...(typeof body.parent_id === "string" && body.parent_id ? { parentResponseRef: body.parent_id } : {}),
        ...(typeof body.session_id === "string" && body.session_id ? { sessionRef: body.session_id } : {}),
      }));
    },
    onResponseChunk(ev) {
      if (!round || ev.flowId !== round.flowId) return;
      lastTs = ev.ts;
      buf += ev.chunk;
      drain(ev.ts);
    },
    onFlowClose(ev) {
      if (!round || ev.flowId !== round.flowId) return;
      if (buf.trim()) handleBlock(buf.replace(/\r\n/g, "\n"), ev.ts);
      finish(ev.ts, "done");
    },
    onTick(ev) {
      if (!round || !lastTs) return;
      if (ev.ts - lastTs >= IDLE_MS) finish(ev.ts, "idle");
    },
    onSessionEnd(ev) {
      if (!round) return;
      if (buf.trim()) handleBlock(buf.replace(/\r\n/g, "\n"), ev.ts);
      finish(ev.ts, "interrupted");
    },
  };
}
