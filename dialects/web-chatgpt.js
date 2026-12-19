// ChatGPT 网页版方言（v4）。emit 契约见 100 号工单 §4.1，实测分析见 124 号工单。
// @default-route: {"match":{"hosts":["chatgpt.com"],"methods":["POST"],"path":"/backend-api/f/conversation"},"conversation_key":"flow","provider":"openai-web","source":"chatgpt.com"}
//
// 协议特征（基于 2026-12-18 实测 9 份 /backend-api/f/conversation FULL 样本）：
//   POST body  JSON：{ action, model, conversation_id, parent_message_id, messages: [{ id, author, content, metadata }] }
//   RESP body  SSE（event: delta_encoding / data: "v1"），event: delta 使用粘性 p / o（省略即沿用上一帧）：
//                - p="" o="add"  v={ message }        切换当前消息上下文（role/content_type/recipient）
//                - p="/message/content/parts/0" o="append"|"replace"|"truncate"  增量更新正文
//                - p="" o="patch" v=[{ p, o, v }, ...] 批量子操作
//                - p="/message/content/thoughts/<i>/summary"  推理摘要
//                - data: {"type":"message_stream_complete"} / data: [DONE]  正常收尾
//
// 仅保留 role==="assistant" && content_type==="text" && recipient∈{"","all"} 的文本作为回答正文，
// 跳过 tool / web.run 内部调用消息。

// ChatGPT 网页版可能长时间思考 / 搜索 / 生图，流结束靠 message_stream_complete / [DONE] / onFlowClose，
// IDLE 仅作挂死兜底（不能像 Gemini 那样设成 8s，否则 preamble 后工具调用期间会提前结案）
const IDLE = 180000;

function fmtBytes(n) {
  if (!n || n <= 0) return "";
  if (n >= 1048576) return `${(n / 1048576).toFixed(1)}MB`;
  if (n >= 1024) return `${(n / 1024).toFixed(1)}KB`;
  return `${n}B`;
}

function isExactConvPath(url) {
  const path = String(url || "").split("?")[0].replace(/\/+$/, "");
  return path.endsWith("/backend-api/f/conversation");
}

function extractPrompts(messages) {
  const prompts = [];
  for (const msg of Array.isArray(messages) ? messages : []) {
    const role = msg?.author?.role;
    if (role && role !== "user") continue;
    const parts = msg?.content?.parts;
    if (Array.isArray(parts)) {
      for (const part of parts) {
        if (typeof part === "string" && part.trim()) {
          prompts.push(part);
        } else if (part && typeof part === "object") {
          if (part.content_type === "image_asset_pointer") {
            const dims = part.width && part.height ? `${part.width}x${part.height}` : "";
            const sz = fmtBytes(part.size_bytes);
            const meta = [dims, sz].filter(Boolean).join(", ");
            prompts.push(meta ? `[图片: ${meta}]` : "[图片]");
          } else if (part.text) {
            prompts.push(String(part.text));
          }
        }
      }
    }
    const atts = msg?.metadata?.attachments;
    if (Array.isArray(atts)) {
      for (const a of atts) {
        const name = a?.name || a?.id || "unnamed";
        const mime = a?.mimeType || a?.mime_type || "";
        const sz = fmtBytes(a?.size);
        const meta = [mime, sz].filter(Boolean).join(", ");
        prompts.push(meta ? `[附件: ${name} (${meta})]` : `[附件: ${name}]`);
      }
    }
  }
  return prompts;
}

export function createAccumulator(handlers) {
  let round = null;        // { callId, flowId, tsStart }
  let buf = "";            // 跨 chunk SSE 文本缓冲
  let curP = "", curO = "";
  let curRole = "", curCtype = "", curRecip = "", curMsgId = "";
  let curText = "";        // 当前 assistant/text/all 消息文本
  let segments = [];       // 本轮已切换走的非空 assistant/text/all 段落
  let thinking = [];       // 去重后的推理摘要
  let thinkingSet = new Set();
  let responseRef = null;
  let lastTs = 0;
  let seq = 0;

  function resetStream() {
    buf = "";
    curP = ""; curO = "";
    curRole = ""; curCtype = ""; curRecip = ""; curMsgId = "";
    curText = "";
    segments = [];
    thinking = [];
    thinkingSet = new Set();
    responseRef = null;
    lastTs = 0;
  }

  function isAnswerMsg() {
    return curRole === "assistant" && curCtype === "text" && (!curRecip || curRecip === "all");
  }

  function fullAnswer() {
    const all = curText.trim() ? [...segments, curText.trim()] : segments;
    return all.join("\n\n");
  }

  function addThought(s) {
    const t = String(s || "").trim();
    if (!t || thinkingSet.has(t)) return;
    thinkingSet.add(t);
    thinking.push(t);
  }

  function finish(ts, stopReason) {
    if (!round) return;
    const text = fullAnswer();
    handlers.emit(JSON.stringify({
      type: "call_end",
      callId: round.callId,
      tsEnd: ts,
      responseRef,
      thinking: thinking.join("\n"),
      text,
      stopReason,
    }));
    round = null;
    resetStream();
  }

  function handleMessageAdd(msg, ts) {
    if (isAnswerMsg() && curText.trim()) {
      segments.push(curText.trim());
    }
    curText = "";
    curMsgId = typeof msg?.id === "string" ? msg.id : "";
    curRole = msg?.author?.role || "";
    curCtype = msg?.content?.content_type || "";
    curRecip = msg?.recipient || "";

    if (isAnswerMsg()) {
      if (curMsgId) responseRef = curMsgId;
      const p0 = msg?.content?.parts?.[0];
      if (typeof p0 === "string" && p0) {
        curText = p0;
        lastTs = ts;
      }
    } else if (curRole === "assistant" && curCtype === "thoughts") {
      const list = msg?.content?.thoughts;
      if (Array.isArray(list)) {
        for (const th of list) {
          if (th?.summary) addThought(th.summary);
          else if (th?.content) addThought(th.content);
        }
      }
    }
  }

  function applyOp(p, o, v, ts) {
    if (p === "" && o === "add" && v && typeof v === "object" && v.message) {
      handleMessageAdd(v.message, ts);
      return;
    }
    if (p === "/message/content/parts/0") {
      if (!isAnswerMsg()) return;
      if (o === "append" && typeof v === "string") {
        curText += v;
        lastTs = ts;
      } else if (o === "replace" && typeof v === "string") {
        curText = v;
        lastTs = ts;
      } else if (o === "truncate" && typeof v === "number" && v >= 0) {
        curText = curText.slice(0, v);
        lastTs = ts;
      }
      return;
    }
    if (o === "replace" && /^\/message\/content\/thoughts\/\d+\/summary$/.test(p) && typeof v === "string") {
      addThought(v);
    }
  }

  function handleSseBlock(block, ts) {
    let evName = "";
    const dataLines = [];
    for (const line of block.split("\n")) {
      if (line.startsWith("event:")) evName = line.slice(6).trim();
      else if (line.startsWith("data:")) dataLines.push(line.slice(5).trimStart());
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
    if (evName === "delta") {
      if (typeof obj.p === "string") curP = obj.p;
      if (typeof obj.o === "string") curO = obj.o;
      const p = typeof obj.p === "string" ? obj.p : curP;
      const o = typeof obj.o === "string" ? obj.o : curO;
      if (o === "patch" && Array.isArray(obj.v)) {
        for (const op of obj.v) {
          if (op && typeof op === "object") applyOp(String(op.p || ""), String(op.o || ""), op.v, ts);
        }
      } else if ("v" in obj) {
        applyOp(p, o, obj.v, ts);
      }
      return;
    }
    if (obj.type === "message_stream_complete") {
      finish(ts, "done");
    }
  }

  function drainSse(ts) {
    buf = buf.replace(/\r\n/g, "\n");
    let idx;
    while ((idx = buf.indexOf("\n\n")) !== -1) {
      const block = buf.slice(0, idx);
      buf = buf.slice(idx + 2);
      if (block.trim()) handleSseBlock(block, ts);
      if (!round) break;
    }
  }

  return {
    onRequest(ev) {
      if (ev.method !== "POST" || !isExactConvPath(ev.url)) return;
      let body;
      try { body = JSON.parse(ev.body || "{}"); } catch { return; }
      finish(ev.ts, "superseded");
      resetStream();
      const prompts = extractPrompts(body.messages);
      const model = typeof body.model === "string" ? body.model : "";
      const sessionRef = typeof body.conversation_id === "string" ? body.conversation_id : "";
      const parentResponseRef = typeof body.parent_message_id === "string" ? body.parent_message_id : "";
      round = { callId: `cg-${++seq}`, flowId: ev.flowId, tsStart: ev.ts };
      handlers.emit(JSON.stringify({
        type: "call_start",
        callId: round.callId,
        tsStart: ev.ts,
        flowId: ev.flowId,
        model,
        ...(prompts.length ? { prompts } : { rawRequest: String(ev.body || "").slice(0, 65536) }),
        ...(parentResponseRef ? { parentResponseRef } : {}),
        ...(sessionRef ? { sessionRef } : {}),
      }));
    },
    onResponseChunk(ev) {
      if (!round || ev.flowId !== round.flowId) return;
      lastTs = ev.ts;
      buf += ev.chunk;
      drainSse(ev.ts);
    },
    onFlowClose(ev) {
      if (!round || ev.flowId !== round.flowId) return;
      if (buf.trim()) handleSseBlock(buf.replace(/\r\n/g, "\n"), ev.ts);
      finish(ev.ts, "done");
    },
    onTick(ev) {
      if (!round || !lastTs) return;
      if (ev.ts - lastTs >= IDLE) finish(ev.ts, "idle");
    },
    onSessionEnd(ev) {
      if (!round) return;
      if (buf.trim()) handleSseBlock(buf.replace(/\r\n/g, "\n"), ev.ts);
      finish(ev.ts, "interrupted");
    },
  };
}
