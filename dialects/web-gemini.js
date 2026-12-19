// Gemini 网页版方言（v4）。emit 契约见 100 号工单 §4.1。
//
// 一轮对话 = 几个 POST + 一个 GET 回答流，共用一个 gsessionid（conversationKey，每轮换新）。
// 路径是 protobuf 字段号，从 FULL 样本实测得出：
//   POST ofs=0  头部   [1,8,5,1,72,1] 会话 id c_…；[1,8,5,1,1,1] 提问（部分轮次）
//                          [1,8,5,1,85,2] 自动起的标题，不要
//   POST ofs=1  新输入 [2,9,1] 提问（多数轮次）
//   POST 7B 探针 / ofs=2 控制包 / TYPE=terminate 收尾   无内容
//   GET         回答流 帧 = "<长度>\n[[序号,["<b64>"]]]"，每帧一个到此刻为止的快照：
//                          [2,7,1,2,1] 响应 id r_…；回答正文在候选 [2,7,1,4,4,5] 之下，
//                          12-06 的实录在 [38,1,1]，12-14 起在 [2,1]——路径随版本变过；
//                          同一候选下的 31 是回答附带的生成文件：31.10 文件名、31.5 正文、
//                          31.14.5 类型（108 号）；正文和文件都是"后一帧覆盖前一帧"
// JS 只交当轮的新提问和新回答，不做压缩。

// 这个脚本不声明自己匹配哪条 URL：主机、路径、会话键、来源都在 routes.json 的
// dialect-web-gemini 路由里（107 号）。方言的身份就是文件名 web-gemini。

// ―― protobuf：按字段号下钻 ――
// 宿主的 Lis.b64decode 返回"每字符一个字节"的二进制字符串，这里直接在它上面走。

// 字段号为 want 的全部子消息（同一字段号可以出现多次，比如一轮里的多个生成文件）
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

// 逐层下钻，取第一个子消息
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

// 叶子文本（去首尾空白）
function text(buf, path) {
  const leaf = dig(buf, path);
  return leaf ? utf8(leaf).trim() : "";
}

// 回答流的帧解析（跨 chunk 缓冲）：返回 [新偏移, 本批载荷]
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
    } catch { /* 坏帧丢弃 */ }
    i = end;
  }
  return [i, out];
}

const promptPaths = [[1, 8, 5, 1, 1, 1], [2, 9, 1]];
const candidate = [2, 7, 1, 4, 4, 5];   // 回答容器
const answerPaths = [[...candidate, 2, 1], [...candidate, 38, 1, 1]];
const FILE_QUIET = 2000;   // 收尾包之后，生成文件多久不变算写完
const IDLE = 8000;         // 回答多久没有新内容算结束

export function createAccumulator(handlers) {
  let round = null;              // { callId, tsStart, flowId }
  let answer = "";               // 回答正文（后一帧快照覆盖前一帧）
  const files = new Map();       // 文件名 → { name, type, content }
  let responseRef = null;
  let buf = "", off = 0;         // 回答流帧缓冲
  let lastTs = 0;                // 最后一个带来正文的帧，或文件最后一次变化（noop 心跳不算）
  let lastFileTs = 0;            // 文件最后一次变化
  let ending = false;            // 收尾包到了，但文件还在长：等它停了再结案
  let answerFlow = null;         // 承载回答的连接（一轮里还有几个 POST 连接，它们关闭不算）
  let sessionRef = "";           // 会话 id 只在头部包里出现；提问多半在后面的包里，所以记在会话上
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

  // 一帧快照里的正文和生成文件
  function take(payload, ev) {
    responseRef ||= text(payload, [2, 7, 1, 2, 1]);
    // 新对话第 1 轮 POST 还没有 c_...，服务端在 GET 回答流的 [2,7,1,4,4,2,1] 返回
    sessionRef ||= text(payload, [2, 7, 1, 4, 4, 2, 1]);
    const t = answerPaths.map((path) => text(payload, path)).filter(Boolean).sort((a, b) => b.length - a.length)[0];
    if (t) { answer = t; lastTs = ev.ts; answerFlow = ev.flowId; }
    const cand = dig(payload, candidate);
    for (const f of cand ? children(cand, 31) : []) {
      const name = text(f, [10]);
      const leaf = dig(f, [5]);
      const content = leaf ? utf8(leaf) : "";
      if (!name || files.get(name)?.content === content) continue; // 没名字的不算；这帧没变
      files.set(name, { name, type: text(f, [14, 5]), content });
      lastTs = lastFileTs = ev.ts; answerFlow = ev.flowId;
    }
  }

  function start(ev, prompts, sessionRef) {
    finish(ev.ts, "superseded"); // 上一轮还没结：新提问到来即结案
    round = { callId: `g-${++seq}`, tsStart: ev.ts, flowId: ev.flowId };
    handlers.emit(JSON.stringify({
      type: "call_start", callId: round.callId, tsStart: ev.ts, flowId: round.flowId,
      model: "gemini-web", prompts, sessionRef,
    }));
  }

  return {
    onRequest(ev) {
      if (ev.method !== "POST") return;
      if (/TYPE=terminate/.test(ev.url)) {
        // 文件是流式写的，尾部可能晚于收尾包：还在变就先不结案，交给 onTick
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
