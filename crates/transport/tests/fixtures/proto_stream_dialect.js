// v4 管线端到端测试夹具（长度前缀帧 + base64 protobuf 多连接快照解码器）。
// 纯测试夹具，不含任何真实域名或商业站点耦合。

function children(buf, want) {
  const out = [];
  let i = 0;
  while (i < buf.length) {
    let tag = 0, len = 0, shift = 0, c;
    do { c = buf.charCodeAt(i++); tag += (c & 0x7f) * 2 ** shift; shift += 7; } while (c & 0x80);
    const wt = tag & 7;
    if (wt === 0) { while (buf.charCodeAt(i++) & 0x80); continue; }
    if (wt === 1) { i += 8; continue; }
    if (wt === 5) { i += 4; continue; }
    if (wt !== 2) return out;
    shift = 0;
    do { c = buf.charCodeAt(i++); len += (c & 0x7f) * 2 ** shift; shift += 7; } while (c & 0x80);
    if (tag >> 3 === want) out.push(buf.slice(i, i + len));
    i += len;
  }
  return out;
}

function dig(buf, path) {
  for (const n of path) {
    buf = children(buf, n)[0];
    if (!buf) return null;
  }
  return buf;
}

function utf8(buf) {
  try { return Lis.utf8decode(buf); } catch { return ""; }
}

function text(buf, path) {
  const leaf = dig(buf, path);
  return leaf ? utf8(leaf).trim() : "";
}

function frames(buf, from) {
  const out = [];
  let i = from;
  while (i < buf.length) {
    const m = /^\s*(\d+)\s?\n/.exec(buf.slice(i, i + 24));
    if (!m) break;
    const end = i + m[0].length + Number(m[1]);
    if (end > buf.length) break;
    try {
      const pair = JSON.parse(buf.slice(i + m[0].length, end))[0];
      if (typeof pair?.[1]?.[0] === "string") out.push(pair[1][0]);
    } catch {}
    i = end;
  }
  return [i, out];
}

const promptPaths = [[1, 8, 5, 1, 1, 1], [2, 9, 1]];
const candidate = [2, 7, 1, 4, 4, 5];
const answerPaths = [[...candidate, 2, 1], [...candidate, 38, 1, 1]];
const FILE_QUIET = 2000;
const IDLE = 8000;

export function createAccumulator(handlers) {
  let round = null;
  let answer = "";
  const files = new Map();
  let responseRef = null;
  let buf = "", off = 0;
  let lastTs = 0;
  let lastFileTs = 0;
  let ending = false;
  let answerFlow = null;
  let sessionRef = "";
  let seq = 0;

  function finish(ts, stopReason) {
    if (!round) return;
    handlers.emit(JSON.stringify({
      type: "call_end", callId: round.callId, tsEnd: ts,
      responseRef, ...(sessionRef ? { sessionRef } : {}),
      text: answer, stopReason: ending ? "done" : stopReason,
      ...(files.size ? { files: [...files.values()] } : {}),
    }));
    round = null; answer = ""; files.clear(); responseRef = null; buf = ""; off = 0;
    answerFlow = null; ending = false;
  }

  function take(payload, ev) {
    responseRef ||= text(payload, [2, 7, 1, 2, 1]);
    sessionRef ||= text(payload, [2, 7, 1, 4, 4, 2, 1]);
    const t = answerPaths.map((path) => text(payload, path)).filter(Boolean).sort((a, b) => b.length - a.length)[0];
    if (t) { answer = t; lastTs = ev.ts; answerFlow = ev.flowId; }
    const cand = dig(payload, candidate);
    for (const f of cand ? children(cand, 31) : []) {
      const name = text(f, [10]);
      const leaf = dig(f, [5]);
      const content = leaf ? utf8(leaf) : "";
      if (!name || files.get(name)?.content === content) continue;
      files.set(name, { name, type: text(f, [14, 5]), content });
      lastTs = lastFileTs = ev.ts; answerFlow = ev.flowId;
    }
  }

  function start(ev, prompts, sessionRef) {
    finish(ev.ts, "superseded");
    round = { callId: `p-${++seq}`, tsStart: ev.ts, flowId: ev.flowId };
    handlers.emit(JSON.stringify({
      type: "call_start", callId: round.callId, tsStart: ev.ts, flowId: round.flowId,
      model: "proto-fixture", prompts, sessionRef,
    }));
  }

  return {
    onRequest(ev) {
      if (ev.method !== "POST") return;
      if (/TYPE=terminate/.test(ev.url)) {
        if (files.size && ev.ts - lastFileTs < FILE_QUIET) return void (ending = true);
        return finish(ev.ts, "done");
      }
      const data = Lis.formField(ev.body, "req0___data__");
      if (!data) return;
      let payload;
      try { payload = Lis.b64decode(data); } catch { return; }
      sessionRef = text(payload, [1, 8, 5, 1, 72, 1]) || sessionRef;
      const prompts = promptPaths.map((p) => text(payload, p)).filter(Boolean);
      if (prompts.length) start(ev, prompts, sessionRef);
    },
    onResponseChunk(ev) {
      if (!round) return;
      buf += ev.chunk;
      let payloads;
      [off, payloads] = frames(buf, off);
      for (const b64 of payloads) {
        let p;
        try { p = Lis.b64decode(b64); } catch { continue; }
        take(p, ev);
      }
    },
    onFlowClose(ev) { if ((answer || files.size) && ev.flowId === answerFlow) finish(ev.ts, "done"); },
    onTick(ev) {
      if (!round || !(answer || files.size)) return;
      const idle = ev.ts - (ending ? lastFileTs : lastTs);
      if (idle >= (ending ? FILE_QUIET : IDLE)) finish(ev.ts, ending ? "done" : "idle");
    },
    onSessionEnd(ev) { finish(ev.ts, "interrupted"); },
  };
}
