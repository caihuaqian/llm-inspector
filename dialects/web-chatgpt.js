// ChatGPT 网页版方言（v4, v1.1.0）。emit 契约见 100 号工单 §4.1，实测分析见 124 号工单。
// @default-route: {"match":{"hosts":["chatgpt.com"],"methods":["POST"],"pathSuffix":["/backend-api/f/conversation","/backend-anon/f/conversation","/unauth-mweb/conversation/updates","/mweb/conversation/updates"]},"conversation_key":"flow","provider":"openai-web","source":"chatgpt.com"}
//
// 兼容两套协议：
// 1. 已登录 / 经典匿名网页版（POST /backend-api/f/conversation | /backend-anon/f/conversation）：
//    - POST body JSON：{ action, model, conversation_id, parent_message_id, messages }
//    - RESP body SSE（event: delta_encoding / data: "v1"），粘性 p / o 增量拼接
// 2. 未登录访客 / mweb 架构（POST /unauth-mweb/conversation/updates | /mweb/conversation/updates）：
//    - POST body x-www-form-urlencoded（或 JSON）：prompt=...&conversationState={"backendConversationId", "parentMessageId"}
//    - RESP body NDJSON（application/vnd.openai.conversation-source+ndjson）：
//        - {"type":"control","detail":{"kind":"conversation-id","conversationId":"..."}}
//        - {"type":"content","messageId":"...","dil":{"fallbackMarkdown":"累积全文"},"markdown":"..."}
//        - {"type":"end","version":2}

const IDLE = 180000;

function fmtBytes(n) {
  if (!n || n <= 0) return "";
  if (n >= 1048576) return `${(n / 1048576).toFixed(1)}MB`;
  if (n >= 1024) return `${(n / 1024).toFixed(1)}KB`;
  return `${n}B`;
}

function detectConvMode(url) {
  const path = String(url || "").split("?")[0].replace(/\/+$/, "");
  if (path.endsWith("/backend-api/f/conversation") || path.endsWith("/backend-anon/f/conversation")) {
    return "sse";
  }
  if (path.endsWith("/unauth-mweb/conversation/updates") || path.endsWith("/mweb/conversation/updates")) {
    return "ndjson";
  }
  return null;
}

function safeDecodeFormComponent(s) {
  const plusReplaced = String(s || "").replace(/\+/g, " ");
  try {
    return decodeURIComponent(plusReplaced);
  } catch {
    return plusReplaced;
  }
}

function parseFormUrlEncoded(raw) {
  const out = {};
  for (const pair of String(raw || "").split("&")) {
    if (!pair) continue;
    const eq = pair.indexOf("=");
    if (eq === -1) {
      out[safeDecodeFormComponent(pair)] = "";
    } else {
      const k = safeDecodeFormComponent(pair.slice(0, eq));
      const v = safeDecodeFormComponent(pair.slice(eq + 1));
      out[k] = v;
    }
  }
  return out;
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

function parseNdjsonRequest(rawBody) {
  const trimmed = String(rawBody || "").trim();
  let params = {};
  if (trimmed.startsWith("{")) {
    try { params = JSON.parse(trimmed); } catch { return null; }
  } else {
    params = parseFormUrlEncoded(rawBody);
  }
  let convState = {};
  if (typeof params.conversationState === "string" && params.conversationState.trim()) {
    try { convState = JSON.parse(params.conversationState); } catch {}
  } else if (params.conversationState && typeof params.conversationState === "object") {
    convState = params.conversationState;
  }

  const prompts = [];
  if (typeof params.prompt === "string" && params.prompt.trim()) {
    prompts.push(params.prompt);
  }
  let imgAtts = params.imageAttachments;
  if (typeof imgAtts === "string" && imgAtts.trim().startsWith("[")) {
    try { imgAtts = JSON.parse(imgAtts); } catch { imgAtts = null; }
  }
  if (Array.isArray(imgAtts)) {
    for (const img of imgAtts) {
      const name = img?.name || img?.fileName || "";
      prompts.push(name ? `[图片: ${name}]` : "[图片]");
    }
  }

  const model = typeof params.model === "string" && params.model
    ? params.model
    : (typeof convState.model === "string" ? convState.model : "");
  const sessionRef = typeof convState.backendConversationId === "string" && convState.backendConversationId
    ? convState.backendConversationId
    : (typeof convState.conversationId === "string" ? convState.conversationId : "");
  const rawParent = typeof convState.parentMessageId === "string" ? convState.parentMessageId : "";
  const parentResponseRef = rawParent && rawParent !== "client-created-root" ? rawParent : "";

  return { prompts, model, sessionRef, parentResponseRef };
}

export function createAccumulator(handlers) {
  let round = null;        // { callId, flowId, tsStart, mode }
  let buf = "";            // 跨 chunk 文本缓冲（SSE 或 NDJSON）
  let curP = "", curO = "";
  let curRole = "", curCtype = "", curRecip = "", curMsgId = "";
  let curText = "";        // 当前 assistant 消息累积文本
  let segments = [];       // 本轮已切换走的非空 assistant 段落
  let thinking = [];       // 去重后的推理摘要
  let thinkingSet = new Set();
  let responseRef = null;
  let ndSessionRef = "";   // NDJSON 响应流里下发的 conversationId（供首轮 call_end 回填）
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
    ndSessionRef = "";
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
      ...(ndSessionRef ? { sessionRef: ndSessionRef } : {}),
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

  function handleNdjsonLine(line, ts) {
    const raw = line.trim();
    if (!raw) return;
    let obj;
    try { obj = JSON.parse(raw); } catch {
      handlers.emit(JSON.stringify({ type: "error" }));
      return;
    }
    if (!obj || typeof obj !== "object") return;

    if (obj.type === "control") {
      const d = obj.detail || {};
      if (typeof d.conversationId === "string" && d.conversationId) {
        ndSessionRef = d.conversationId;
      }
      if (typeof d.messageId === "string" && d.messageId && !responseRef) {
        responseRef = d.messageId;
      }
      return;
    }

    if (obj.type === "state") {
      if (!ndSessionRef && obj.conversationState) {
        let cs = obj.conversationState;
        if (typeof cs === "string") {
          try { cs = JSON.parse(cs); } catch { cs = null; }
        }
        if (cs && typeof cs.backendConversationId === "string" && cs.backendConversationId) {
          ndSessionRef = cs.backendConversationId;
        }
      }
      return;
    }

    if (obj.type === "content") {
      const mid = typeof obj.messageId === "string" ? obj.messageId : "";
      if (mid) {
        if (curMsgId && curMsgId !== mid && curText.trim()) {
          segments.push(curText.trim());
          curText = "";
        }
        curMsgId = mid;
        responseRef = mid;
      }
      const fb = obj?.dil?.fallbackMarkdown;
      if (typeof fb === "string" && fb.length > 0) {
        // dil.fallbackMarkdown 为当前消息的最新累积快照
        curText = fb;
        lastTs = ts;
      } else if (!obj.dil && typeof obj.markdown === "string" && obj.markdown.length > 0) {
        if (obj.mode === "append") curText += obj.markdown;
        else curText = obj.markdown;
        lastTs = ts;
      }
      if (typeof obj.thinking === "string") addThought(obj.thinking);
      if (Array.isArray(obj.thoughts)) {
        for (const th of obj.thoughts) {
          if (typeof th === "string") addThought(th);
          else if (th?.summary) addThought(th.summary);
          else if (th?.content) addThought(th.content);
        }
      }
      return;
    }

    if (obj.type === "end") {
      finish(ts, "done");
    }
  }

  function drainNdjson(ts) {
    buf = buf.replace(/\r\n/g, "\n");
    let idx;
    while ((idx = buf.indexOf("\n")) !== -1) {
      const line = buf.slice(0, idx);
      buf = buf.slice(idx + 1);
      if (line.trim()) handleNdjsonLine(line, ts);
      if (!round) break;
    }
  }

  return {
    onRequest(ev) {
      if (ev.method !== "POST") return;
      const mode = detectConvMode(ev.url);
      if (!mode) return;

      let prompts = [];
      let model = "";
      let sessionRef = "";
      let parentResponseRef = "";

      if (mode === "sse") {
        let body;
        try { body = JSON.parse(ev.body || "{}"); } catch { return; }
        prompts = extractPrompts(body.messages);
        model = typeof body.model === "string" ? body.model : "";
        sessionRef = typeof body.conversation_id === "string" ? body.conversation_id : "";
        parentResponseRef = typeof body.parent_message_id === "string" ? body.parent_message_id : "";
      } else {
        const parsed = parseNdjsonRequest(ev.body);
        if (!parsed) return;
        prompts = parsed.prompts;
        model = parsed.model;
        sessionRef = parsed.sessionRef;
        parentResponseRef = parsed.parentResponseRef;
      }

      finish(ev.ts, "superseded");
      resetStream();
      ndSessionRef = sessionRef;
      round = { callId: `cg-${++seq}`, flowId: ev.flowId, tsStart: ev.ts, mode };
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
      if (round.mode === "ndjson") drainNdjson(ev.ts);
      else drainSse(ev.ts);
    },
    onFlowClose(ev) {
      if (!round || ev.flowId !== round.flowId) return;
      if (buf.trim()) {
        if (round.mode === "ndjson") handleNdjsonLine(buf.replace(/\r\n/g, "\n"), ev.ts);
        else handleSseBlock(buf.replace(/\r\n/g, "\n"), ev.ts);
      }
      finish(ev.ts, "done");
    },
    onTick(ev) {
      if (!round || !lastTs) return;
      if (ev.ts - lastTs >= IDLE) finish(ev.ts, "idle");
    },
    onSessionEnd(ev) {
      if (!round) return;
      if (buf.trim()) {
        if (round.mode === "ndjson") handleNdjsonLine(buf.replace(/\r\n/g, "\n"), ev.ts);
        else handleSseBlock(buf.replace(/\r\n/g, "\n"), ev.ts);
      }
      finish(ev.ts, "interrupted");
    },
  };
}
