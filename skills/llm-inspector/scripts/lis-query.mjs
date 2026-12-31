#!/usr/bin/env node
/**
 * LLM Inspector (LIS) 零依赖只读查询与会话分析 CLI / ESM 库
 * 兼容运行时：Node.js 22.0+ / 24+（兼容各类智能体框架内置 Node 22，无需 npm install，跨 macOS / Linux / Windows）
 *
 * 特性：
 * 1. 使用 node:http 直连 127.0.0.1:8642（天然绕过 HTTP_PROXY 环境变量，自动带合法 Host 头）；
 * 2. 当 :8642 未启动时，自动按需通过 Node 22 内置 node:sqlite (readOnly: true) + blobs/ 离线只读降级；
 * 3. 内置 0.33.0 无进程耦合（PID-Blind）三步会话归类引擎（主会话 / ↳子会话 / ⚙️旁路 / ⑂分叉 / 🗜️压缩）；
 * 4. 内置单轮全量上下文物化与大体积多模态 Blob 解剖（自动配对 tc_ 参数路径与 tr_ inlineData Base64 体积，防止撑爆智能体上下文）。
 */

import http from 'node:http';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { parseArgs } from 'node:util';
import { fileURLToPath } from 'node:url';

const DEFAULT_API = process.env.LIS_API_URL || 'http://127.0.0.1:8642';
const DEFAULT_DATA_DIR = process.env.LIS_DATA_DIR || path.join(os.homedir(), '.llm-inspector');
const IDLE_SPLIT_MS = 30 * 60 * 1000;

// ─── 格式化与安全折叠工具 ────────────────────────────────────────────────────

export function fmtBytes(bytes) {
  const n = Number(bytes) || 0;
  if (n >= 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(2)} MiB`;
  if (n >= 1024) return `${(n / 1024).toFixed(1)} KiB`;
  return `${n} B`;
}

export function fmtTokens(n) {
  const v = Number(n) || 0;
  if (v >= 1_000_000_000) return `${(v / 1_000_000_000).toFixed(2)}B`;
  if (v >= 1_000_000) return `${(v / 1_000_000).toFixed(1)}M`;
  if (v >= 1_000) return `${(v / 1_000).toFixed(1)}k`;
  return String(v);
}

export function fmtMs(ms) {
  if (ms === null || ms === undefined) return '—';
  const v = Number(ms);
  if (!Number.isFinite(v) || v < 0) return '—';
  if (v >= 60_000) return `${(v / 60_000).toFixed(1)}m`;
  if (v >= 1_000) return `${(v / 1_000).toFixed(2)}s`;
  return `${Math.round(v)}ms`;
}

export function fmtTime(tsMs, withDate = false) {
  if (!tsMs) return '—';
  const d = new Date(Number(tsMs));
  const pad = (x) => String(x).padStart(2, '0');
  const hms = `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
  if (!withDate) return hms;
  return `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${hms}`;
}

export function procShort(p) {
  if (!p) return 'unknown';
  const base = String(p).split(/[\\/]/).pop() || String(p);
  return base;
}

/** 协议归一化 Token 核算（兼容 cache_read_in_input 为 true/false 的不同协议口径，以及 /api/calls 薄行缺省推断） */
export function tokenAccounting(row) {
  const rawIn = Math.max(0, Number(row.input_tokens) || 0);
  const cacheRead = Math.max(0, Number(row.cache_read) || 0);
  const cacheWrite = Math.max(0, Number(row.cache_write) || 0);
  const inIncludesCache =
    row.cache_read_in_input !== undefined && row.cache_read_in_input !== null
      ? Boolean(row.cache_read_in_input)
      : cacheRead > 0 && rawIn >= cacheRead && !/anthropic/i.test(String(row.provider || ''));
  const totalInput = inIncludesCache ? Math.max(rawIn, cacheRead) + cacheWrite : rawIn + cacheRead + cacheWrite;
  const uncachedInput = Math.max(0, totalInput - cacheRead);
  const hitRate = totalInput > 0 ? Math.min(1, cacheRead / totalInput) : null;
  return { totalInput, cacheRead, cacheWrite, uncachedInput, hitRate, output: Math.max(0, Number(row.output_tokens) || 0) };
}

/** 自动折叠长 Base64 inlineData，避免单块图片/视频撑爆调用方智能体上下文 */
export function scrubLargeBase64(text) {
  if (!text || text.length < 1024) return text || '';
  return text.replace(/"data"\s*:\s*"([A-Za-z0-9+/=\r\n]{512,})"/g, (_m, b64) => {
    const rawEst = Math.round((b64.length * 3) / 4);
    return `"data":"[base64 omitted: ${b64.length.toLocaleString()} chars (~${fmtBytes(rawEst)})]"`;
  });
}

/** 从包裹了 <USER_REQUEST> 等系统标签的文本中提取干净人类提问 */
export function extractCleanUserPrompt(raw) {
  if (!raw) return '';
  let text = raw;
  try {
    const v = JSON.parse(raw);
    if (typeof v === 'string') text = v;
    else if (v && typeof v === 'object') {
      if (typeof v.text === 'string') text = v.text;
      else if (typeof v.input_text === 'string') text = v.input_text;
      else if (typeof v.content === 'string') text = v.content;
      else if (Array.isArray(v.parts)) {
        text = v.parts.map((p) => (typeof p?.text === 'string' ? p.text : '')).filter(Boolean).join('\n');
      }
    }
  } catch {
    /* keep raw */
  }
  const uIdx = text.indexOf('<USER_REQUEST>');
  if (uIdx >= 0) {
    const start = uIdx + '<USER_REQUEST>'.length;
    const end = text.indexOf('</USER_REQUEST>', start);
    return (end >= 0 ? text.slice(start, end) : text.slice(start)).trim();
  }
  const lead = text.trimStart();
  if (
    lead.startsWith('<ADDITIONAL_METADATA>') ||
    lead.startsWith('<SYSTEM_MESSAGE>') ||
    lead.startsWith('The following is a <SYSTEM_MESSAGE>') ||
    lead.startsWith('<environment_context>') ||
    lead.startsWith('<permissions instructions>') ||
    lead.startsWith('<system-reminder>') ||
    lead.startsWith('<CONTEXT_SUMMARY>')
  ) {
    return '';
  }
  return text.trim();
}

// ─── HTTP 直连与离线 SQLite 只读双模客户端 ──────────────────────────────────

export class LisClient {
  /**
   * @param {{ apiUrl?: string, dataDir?: string }} [opts]
   */
  constructor(opts = {}) {
    this.apiUrl = (opts.apiUrl || DEFAULT_API).replace(/\/+$/, '');
    this.dataDir = opts.dataDir || DEFAULT_DATA_DIR;
    this._customDataDir = Boolean(opts.dataDir || process.env.LIS_DATA_DIR);
    this._offlineDb = null;
    this._mode = null; // 'http' | 'sqlite'
  }

  /** 使用 node:http 直连，绝不经过 HTTP_PROXY，显式发 Host: 127.0.0.1:<port> */
  httpRequest(method, reqPath, bodyObj = undefined, timeoutMs = 10_000) {
    const u = new URL(this.apiUrl + reqPath);
    const payload = bodyObj !== undefined ? Buffer.from(JSON.stringify(bodyObj), 'utf8') : null;
    return new Promise((resolve, reject) => {
      const req = http.request(
        {
          protocol: u.protocol,
          hostname: u.hostname || '127.0.0.1',
          port: u.port || 8642,
          path: u.pathname + u.search,
          method,
          agent: false,
          headers: {
            Host: `${u.hostname || '127.0.0.1'}:${u.port || 8642}`,
            Accept: 'application/json',
            ...(payload
              ? { 'Content-Type': 'application/json', 'Content-Length': String(payload.length) }
              : {}),
          },
        },
        (res) => {
          const chunks = [];
          res.on('data', (c) => chunks.push(c));
          res.on('end', () => {
            const text = Buffer.concat(chunks).toString('utf8');
            if ((res.statusCode || 500) >= 400) {
              const err = new Error(`HTTP ${res.statusCode} ${reqPath}: ${text.slice(0, 240)}`);
              // @ts-ignore
              err.statusCode = res.statusCode;
              reject(err);
              return;
            }
            resolve(text);
          });
        },
      );
      req.setTimeout(timeoutMs, () => {
        req.destroy(new Error(`Timeout (${timeoutMs}ms) connecting to ${this.apiUrl}${reqPath}`));
      });
      req.on('error', reject);
      if (payload) req.write(payload);
      req.end();
    });
  }

  async getJson(reqPath, timeoutMs = 10_000) {
    const txt = await this.httpRequest('GET', reqPath, undefined, timeoutMs);
    return JSON.parse(txt);
  }

  async postJson(reqPath, bodyObj, timeoutMs = 15_000) {
    const txt = await this.httpRequest('POST', reqPath, bodyObj, timeoutMs);
    return JSON.parse(txt);
  }

  async ensureMode() {
    if (this._mode) return this._mode;
    try {
      const [host] = await Promise.all([
        this.getJson('/api/host-status', 1800).catch(() => null),
        this.getJson('/api/flow-status', 1800),
      ]);
      if (!this._customDataDir && host?.data_dir && fs.existsSync(host.data_dir)) {
        this.dataDir = host.data_dir;
      }
      this._mode = 'http';
      return 'http';
    } catch {
      const dbFile = path.join(this.dataDir, 'traces.sqlite');
      if (!fs.existsSync(dbFile)) {
        throw new Error(`无法连接 ${this.apiUrl}，且本地未找到数据库 ${dbFile}`);
      }
      try {
        const sqliteMod = await import('node:sqlite');
        this._offlineDb = new sqliteMod.DatabaseSync(dbFile, { open: true, readOnly: true });
        this._mode = 'sqlite';
        return 'sqlite';
      } catch (e) {
        throw new Error(
          `本地服务 ${this.apiUrl} 未启动，且当前 Node (${process.version}) 加载离线只读 node:sqlite 失败: ${e.message}`,
        );
      }
    }
  }

  readBlobLocal(cid) {
    if (!cid || cid.includes('/') || cid.includes('..')) return null;
    const p = path.join(this.dataDir, 'blobs', cid);
    try {
      return fs.readFileSync(p, 'utf8');
    } catch {
      return null;
    }
  }

  blobSizeLocal(cid) {
    if (!cid || cid.includes('/') || cid.includes('..')) return null;
    const p = path.join(this.dataDir, 'blobs', cid);
    try {
      return fs.statSync(p).size;
    } catch {
      return null;
    }
  }

  async readBlobText(cid) {
    const local = this.readBlobLocal(cid);
    if (local !== null) return local;
    const mode = await this.ensureMode();
    if (mode === 'http') {
      if (/^[0-9a-f]{64}$/i.test(cid)) {
        return this.httpRequest('GET', `/api/blob/${cid}`);
      }
      return this.httpRequest('GET', `/api/content-blob/${encodeURIComponent(cid)}`);
    }
    return null;
  }

  /** 将简短进程名（如 agy / codex）通过 facets 展开为精确库内 process_name 列表 */
  async resolveProcessNames(procInput) {
    if (!procInput) return [];
    const tokens = String(procInput)
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);
    if (tokens.length === 0) return [];
    try {
      const facets = await this.fetchFacets();
      const matched = new Set();
      for (const tk of tokens) {
        const low = tk.toLowerCase();
        let hit = false;
        for (const p of facets.processes || []) {
          const full = p.process_name || '';
          if (full === tk || full.toLowerCase().includes(low) || procShort(full).toLowerCase() === low) {
            matched.add(full);
            hit = true;
          }
        }
        if (!hit) matched.add(tk);
      }
      return [...matched];
    } catch {
      return tokens;
    }
  }

  async fetchStatus() {
    const mode = await this.ensureMode();
    if (mode === 'http') {
      const [host, flow, facets] = await Promise.all([
        this.getJson('/api/host-status', 2500).catch(() => null),
        this.getJson('/api/flow-status', 2500).catch(() => null),
        this.fetchFacets().catch(() => null),
      ]);
      return { mode: 'http', apiUrl: this.apiUrl, dataDir: host?.data_dir || this.dataDir, host, flow, facets };
    }
    const facets = await this.fetchFacets();
    return { mode: 'sqlite-readonly', apiUrl: this.apiUrl, dataDir: this.dataDir, host: null, flow: null, facets };
  }

  async fetchFacets(fromMs, toMs) {
    const mode = await this.ensureMode();
    if (mode === 'http') {
      const qs = new URLSearchParams();
      if (fromMs !== undefined) qs.set('from_ms', String(fromMs));
      if (toMs !== undefined) qs.set('to_ms', String(toMs));
      const s = qs.toString();
      return this.getJson(`/api/analytics/facets${s ? `?${s}` : ''}`);
    }
    const db = this._offlineDb;
    const bounds = db.prepare('SELECT COALESCE(MIN(id),0) AS min_id, COALESCE(MAX(id),0) AS max_id, COUNT(*) AS total_calls FROM calls').get();
    const procs = db
      .prepare(
        "SELECT COALESCE(process_name, '') AS process_name, COUNT(*) AS calls, MIN(id) AS min_id, MAX(id) AS max_id, MAX(ts_ms) AS last_ts_ms FROM calls WHERE process_name IS NOT NULL AND process_name != '' GROUP BY process_name ORDER BY calls DESC",
      )
      .all();
    return { ...bounds, processes: procs };
  }

  async fetchCalls(filter = {}) {
    const mode = await this.ensureMode();
    const procs = await this.resolveProcessNames(filter.process);
    if (mode === 'http') {
      const qs = new URLSearchParams();
      if (filter.limit) qs.set('limit', String(filter.limit));
      if (filter.before) qs.set('before', String(filter.before));
      if (filter.fromMs !== undefined) qs.set('from_ms', String(filter.fromMs));
      if (filter.toMs !== undefined) qs.set('to_ms', String(filter.toMs));
      if (filter.fromId !== undefined) qs.set('from_id', String(filter.fromId));
      if (filter.toId !== undefined) qs.set('to_id', String(filter.toId));
      if (filter.pid !== undefined) qs.set('pid', String(filter.pid));
      if (procs.length > 0) qs.set('processes', procs.join(','));
      if (filter.model) qs.set('models', String(filter.model));
      if (filter.provider) qs.set('providers', String(filter.provider));
      if (filter.q) qs.set('q', String(filter.q));
      return this.getJson(`/api/calls?${qs.toString()}`);
    }
    const conds = ['1=1'];
    const params = [];
    if (filter.before) { conds.push('id < ?'); params.push(Number(filter.before)); }
    if (filter.fromId !== undefined) { conds.push('id >= ?'); params.push(Number(filter.fromId)); }
    if (filter.toId !== undefined) { conds.push('id <= ?'); params.push(Number(filter.toId)); }
    if (filter.fromMs !== undefined) { conds.push('ts_ms >= ?'); params.push(Number(filter.fromMs)); }
    if (filter.toMs !== undefined) { conds.push('ts_ms < ?'); params.push(Number(filter.toMs)); }
    if (filter.pid !== undefined) { conds.push('pid = ?'); params.push(Number(filter.pid)); }
    if (procs.length > 0) {
      conds.push(`process_name IN (${procs.map(() => '?').join(',')})`);
      params.push(...procs);
    }
    if (filter.model) { conds.push('model LIKE ?'); params.push(`%${filter.model}%`); }
    if (filter.q) { conds.push('(model LIKE ? OR process_name LIKE ? OR session_ref LIKE ?)'); params.push(`%${filter.q}%`, `%${filter.q}%`, `%${filter.q}%`); }
    params.push(Math.min(500, Number(filter.limit) || 30));
    return this._offlineDb
      .prepare(`SELECT * FROM calls WHERE ${conds.join(' AND ')} ORDER BY id DESC LIMIT ?`)
      .all(...params);
  }

  async fetchCallDetail(id) {
    const mode = await this.ensureMode();
    if (mode === 'http') return this.getJson(`/api/calls/${Number(id)}`);
    const row = this._offlineDb.prepare('SELECT * FROM calls WHERE id = ?').get(Number(id));
    if (!row) throw new Error(`Call #${id} not found`);
    return row;
  }

  async fetchCallContent(id) {
    const mode = await this.ensureMode();
    if (mode === 'http') return this.getJson(`/api/call-content/${Number(id)}`);
    const row = await this.fetchCallDetail(id);
    const cids = String(row.delta || '').split(',').map((s) => s.trim()).filter(Boolean);
    const items = cids.map((cid) => ({
      id: cid,
      type: cid.slice(0, 3),
      content: this.readBlobLocal(cid) ?? `[missing blob: ${cid}]`,
      source: 'delta',
    }));
    let prev = null;
    if (row.prev_id) {
      const pRow = this._offlineDb
        .prepare(
          `SELECT p.id, p.model, p.ts_ms, p.delta, p.input_tokens, p.output_tokens, p.cache_read,
                  CASE
                    WHEN p.chain_id = c.prev_id THEN 'chain_id'
                    WHEN p.chain_m1 = c.prev_id THEN 'chain_m1'
                    ELSE 'prefix'
                  END AS via
           FROM calls c
           LEFT JOIN chain_prefixes cp ON cp.chain_value = c.prev_id
           JOIN calls p ON p.id != c.id AND (p.chain_id = c.prev_id OR p.chain_m1 = c.prev_id OR p.id = cp.row_id)
           WHERE c.id = ? AND p.ts_ms <= c.ts_ms
           ORDER BY p.ts_ms DESC LIMIT 1`,
        )
        .get(Number(id));
      if (pRow) {
        const pItems = String(pRow.delta || '').split(',').filter(Boolean).length;
        const itemCount = pRow.via === 'chain_id' ? pItems : pRow.via === 'chain_m1' ? Math.max(0, pItems - 1) : pItems;
        prev = {
          row_id: pRow.id,
          model: pRow.model,
          ts_ms: pRow.ts_ms,
          item_count: itemCount,
          input_tokens: pRow.input_tokens,
          output_tokens: pRow.output_tokens,
          cache_read: pRow.cache_read,
          via: pRow.via,
        };
      }
    }
    return { id: Number(id), items, prev };
  }

  async fetchAnalyticsNodes(filter = {}) {
    const mode = await this.ensureMode();
    const procs = await this.resolveProcessNames(filter.process);
    if (mode === 'http') {
      const qs = new URLSearchParams();
      qs.set('limit', String(Math.min(5000, Number(filter.limit) || 2000)));
      if (filter.before) qs.set('before', String(filter.before));
      if (filter.fromMs !== undefined) qs.set('from_ms', String(filter.fromMs));
      if (filter.toMs !== undefined) qs.set('to_ms', String(filter.toMs));
      if (filter.fromId !== undefined) qs.set('from_id', String(filter.fromId));
      if (filter.toId !== undefined) qs.set('to_id', String(filter.toId));
      if (filter.pid !== undefined) qs.set('pid', String(filter.pid));
      if (procs.length > 0) qs.set('processes', procs.join(','));
      if (filter.model) qs.set('models', String(filter.model));
      if (filter.q) qs.set('q', String(filter.q));
      return this.getJson(`/api/analytics/nodes?${qs.toString()}`, 20_000);
    }
    // 离线只读回退：从 SQLite 构建基础 TopologyNode 列表
    const rows = await this.fetchCalls({ ...filter, limit: filter.limit || 500 });
    const asc = [...rows].sort((a, b) => a.ts_ms - b.ts_ms || a.id - b.id);
    const byChain = new Map();
    const bySess = new Map();
    const out = [];
    for (const r of asc) {
      let prevRowId = null;
      let prevVia = null;
      if (r.prev_id && byChain.has(r.prev_id)) {
        prevRowId = byChain.get(r.prev_id);
        prevVia = 'chain_id';
      } else if (r.session_ref && bySess.has(r.session_ref)) {
        prevRowId = bySess.get(r.session_ref);
        prevVia = 'session_ref';
      }
      if (r.chain_id) byChain.set(r.chain_id, r.id);
      if (r.session_ref) bySess.set(r.session_ref, r.id);
      const cids = String(r.delta || '').split(',').filter(Boolean);
      let userPreview = undefined;
      let hasUserTurn = false;
      for (let i = cids.length - 1; i >= 0; i--) {
        if (cids[i].startsWith('ur_')) {
          const clean = extractCleanUserPrompt(this.readBlobLocal(cids[i]) || '');
          if (clean) {
            hasUserTurn = true;
            userPreview = clean.slice(0, 140);
            break;
          }
        }
      }
      out.push({
        ...r,
        cache_read_in_input: Boolean(r.cache_read_in_input),
        prev_row_id: prevRowId,
        prev_via: prevVia,
        has_prev_id: Boolean(r.prev_id),
        has_user_turn: hasUserTurn,
        user_preview: userPreview,
        delta_counts: {
          sy: cids.filter((x) => x.startsWith('sy_')).length,
          tl: cids.filter((x) => x.startsWith('tl_')).length,
          ur: cids.filter((x) => x.startsWith('ur_')).length,
          tc: cids.filter((x) => x.startsWith('tc_')).length,
          tr: cids.filter((x) => x.startsWith('tr_')).length,
          th: cids.filter((x) => x.startsWith('th_')).length,
          rw: cids.filter((x) => x.startsWith('rw_')).length,
        },
      });
    }
    return out;
  }

  async fetchCacheDiff(id) {
    const mode = await this.ensureMode();
    if (mode !== 'http') throw new Error('cache-diff 需要本地 LLM Inspector HTTP 服务 (:8642) 在线');
    return this.getJson(`/api/analytics/cache-diff/${Number(id)}`);
  }

  async fetchSliceAnatomy(req) {
    const mode = await this.ensureMode();
    if (mode !== 'http') throw new Error('区间 slice-anatomy 需要本地 LLM Inspector HTTP 服务 (:8642) 在线');
    return this.postJson('/api/analytics/slice-anatomy', req);
  }

  async fetchModelSummary(fromMs, toMs) {
    const mode = await this.ensureMode();
    if (mode === 'http') {
      const qs = new URLSearchParams();
      if (fromMs !== undefined) qs.set('from_ms', String(fromMs));
      if (toMs !== undefined) qs.set('to_ms', String(toMs));
      const s = qs.toString();
      return this.getJson(`/api/model-summary${s ? `?${s}` : ''}`);
    }
    const cond = fromMs !== undefined && toMs !== undefined ? 'WHERE ts_ms >= ? AND ts_ms < ?' : '';
    const args = fromMs !== undefined && toMs !== undefined ? [fromMs, toMs] : [];
    const rows = this._offlineDb
      .prepare(
        `SELECT model, GROUP_CONCAT(DISTINCT provider) AS providers, COUNT(*) AS calls,
                SUM(input_tokens) AS input_tokens, SUM(output_tokens) AS output_tokens,
                SUM(cache_read) AS cache_read, CAST(AVG(duration_ms) AS INTEGER) AS avg_duration_ms,
                SUM(CASE WHEN cache_read_in_input THEN input_tokens ELSE input_tokens + cache_read + cache_write END) AS hit_denom
         FROM calls ${cond} GROUP BY model ORDER BY input_tokens DESC`,
      )
      .all(...args);
    const num = rows.reduce((a, r) => a + (Number(r.cache_read) || 0), 0);
    const denom = rows.reduce((a, r) => a + (Number(r.hit_denom) || 0), 0);
    return { rows, cache_hit: { num, denom } };
  }
}

// ─── 150 号极简无进程（PID-Blind）三步会话拓扑还原引擎 ──────────────────────

function isHelperPrompt(p) {
  const s = (p || '').trim();
  return (
    s.startsWith('Classify the following command') ||
    s.includes('command safety') ||
    s.startsWith('Generate a concise title') ||
    s.startsWith('Summarize this conversation in')
  );
}

/**
 * 与前端 analyticsEngine.ts 对齐的无进程耦合三步会话归类算法
 * @param {any[]} rawNodes
 */
export function buildPidBlindSessions(rawNodes) {
  if (!Array.isArray(rawNodes) || rawNodes.length === 0) return [];
  const asc = [...rawNodes].sort((a, b) => a.ts_ms - b.ts_ms || a.id - b.id);
  const byId = new Map(asc.map((n) => [n.id, n]));

  const uf = new Map(asc.map((n) => [n.id, n.id]));
  const find = (x) => {
    let r = x;
    while (uf.get(r) !== r) r = uf.get(r);
    let c = x;
    while (c !== r) {
      const nxt = uf.get(c);
      uf.set(c, r);
      c = nxt;
    }
    return r;
  };
  const union = (a, b) => {
    const ra = find(a);
    const rb = find(b);
    if (ra !== rb) uf.set(Math.max(ra, rb), Math.min(ra, rb));
  };

  // Step 1: prev_row_id（含冲突 session_ref 否决）∪ 相同 session_ref
  const effectiveParent = new Map();
  const bySessRef = new Map();
  for (const n of asc) {
    const sr = (n.session_ref || '').trim();
    let linkedParent = null;
    if (n.prev_row_id !== null && n.prev_row_id !== undefined && byId.has(n.prev_row_id)) {
      const pNode = byId.get(n.prev_row_id);
      const psr = (pNode.session_ref || '').trim();
      if (!(sr && psr && sr !== psr)) {
        union(n.id, n.prev_row_id);
        linkedParent = n.prev_row_id;
      }
    }
    if (sr) {
      if (bySessRef.has(sr)) {
        union(n.id, bySessRef.get(sr));
        if (linkedParent === null) linkedParent = bySessRef.get(sr);
      }
      bySessRef.set(sr, n.id);
    }
    effectiveParent.set(n.id, linkedParent);
  }

  // Step 3a: causal_kind === 'compact' 跨断链缝合进同一主会话
  const chainFirstNode = new Map();
  for (const n of asc) {
    const r = find(n.id);
    if (!chainFirstNode.has(r)) chainFirstNode.set(r, n);
  }
  for (const [, firstN] of chainFirstNode) {
    if (firstN.causal_kind === 'compact' && firstN.causal_parent_id && byId.has(firstN.causal_parent_id)) {
      union(firstN.id, firstN.causal_parent_id);
      if (!effectiveParent.get(firstN.id)) effectiveParent.set(firstN.id, firstN.causal_parent_id);
    }
  }

  // Step 3b: causal_kind === 'spawn' | 'return' 识别为旁路 Sidecar 或 ↳ Subagent 子会话
  const rawClusters = new Map();
  for (const n of asc) {
    const r = find(n.id);
    if (!rawClusters.has(r)) rawClusters.set(r, []);
    rawClusters.get(r).push(n);
  }

  const sidecarsOfRoot = new Map();
  const childrenOfRoot = new Map();
  const absorbedChildRoots = new Set();

  for (const [r, members] of rawClusters) {
    const first = members[0];
    if ((first.causal_kind === 'spawn' || first.causal_kind === 'return') && first.causal_parent_id && byId.has(first.causal_parent_id)) {
      let pRoot = find(first.causal_parent_id);
      if (pRoot === r) continue;
      // 向上收敛到顶层会话
      const visited = new Set([r]);
      while (!visited.has(pRoot)) {
        visited.add(pRoot);
        const pFirst = rawClusters.get(pRoot)?.[0];
        if (pFirst && (pFirst.causal_kind === 'spawn' || pFirst.causal_kind === 'return') && pFirst.causal_parent_id && byId.has(pFirst.causal_parent_id)) {
          pRoot = find(pFirst.causal_parent_id);
        } else {
          break;
        }
      }
      const hasTools = members.some((m) => (m.delta_counts?.tc || 0) > 0 || (m.delta_counts?.tr || 0) > 0 || m.stop_reason === 'tool_use' || m.stop_reason === 'tool_calls');
      const helper = members.length <= 3 && isHelperPrompt(first.user_preview);
      absorbedChildRoots.add(r);
      if ((members.length === 1 && !hasTools) || helper) {
        if (!sidecarsOfRoot.has(pRoot)) sidecarsOfRoot.set(pRoot, []);
        sidecarsOfRoot.get(pRoot).push(...members);
      } else {
        if (!childrenOfRoot.has(pRoot)) childrenOfRoot.set(pRoot, []);
        childrenOfRoot.get(pRoot).push({ parentCallId: first.causal_parent_id, members });
      }
    }
  }

  const buildOneSession = (members, sidecarNodes = [], childGroups = [], parentCallId = null) => {
    const sorted = [...members].sort((a, b) => a.ts_ms - b.ts_ms || a.id - b.id);
    const idSet = new Set(sorted.map((x) => x.id));

    // Step 2: 多世代主干回溯（保留 >=3 轮历史 Epoch，仅将 <=2 轮死胡同短枝剥离为 branchTurns）
    const childrenMap = new Map();
    for (const n of sorted) {
      const p = effectiveParent.get(n.id);
      if (p !== null && p !== undefined && idSet.has(p)) {
        if (!childrenMap.has(p)) childrenMap.set(p, []);
        childrenMap.get(p).push(n.id);
      }
    }
    const trunkSet = new Set();
    const walkBack = (leafId) => {
      const pathIds = [];
      let cur = leafId;
      const guard = new Set();
      while (cur !== null && cur !== undefined && idSet.has(cur) && !trunkSet.has(cur) && !guard.has(cur)) {
        guard.add(cur);
        pathIds.push(cur);
        cur = effectiveParent.get(cur);
      }
      return pathIds;
    };
    if (sorted.length > 0) {
      for (const id of walkBack(sorted[sorted.length - 1].id)) trunkSet.add(id);
      for (let i = sorted.length - 2; i >= 0; i--) {
        const n = sorted[i];
        if (trunkSet.has(n.id)) continue;
        const isLeaf = !childrenMap.has(n.id) || childrenMap.get(n.id).length === 0;
        if (!isLeaf) continue;
        const sub = walkBack(n.id);
        if (sub.length >= 3) {
          for (const id of sub) trunkSet.add(id);
        }
      }
    }

    const mainTurns = [];
    const branchTurns = [];
    for (const n of sorted) {
      if (trunkSet.has(n.id)) mainTurns.push(n);
      else branchTurns.push(n);
    }

    // 识别压缩点与缓存骤降点
    const compacts = [];
    const cacheCliffs = [];
    let totalIn = 0;
    let totalCache = 0;
    let totalOut = 0;
    let peakInput = 0;
    let firstPrompt = null;
    let lastPrompt = null;
    const modelCnt = new Map();

    for (let i = 0; i < mainTurns.length; i++) {
      const cur = mainTurns[i];
      const acct = tokenAccounting(cur);
      totalIn += acct.totalInput;
      totalCache += acct.cacheRead;
      totalOut += acct.output;
      if (acct.totalInput > peakInput) peakInput = acct.totalInput;
      modelCnt.set(cur.model, (modelCnt.get(cur.model) || 0) + 1);
      if (cur.user_preview) {
        if (!firstPrompt) firstPrompt = cur.user_preview;
        lastPrompt = cur.user_preview;
      }
      if (i > 0) {
        const prev = mainTurns[i - 1];
        const pAcct = tokenAccounting(prev);
        const dropRatio = pAcct.totalInput > 0 ? acct.totalInput / pAcct.totalInput : 1;
        if (
          cur.causal_kind === 'compact' ||
          (pAcct.totalInput >= 20_000 && dropRatio < 0.68 && (pAcct.totalInput - acct.totalInput) >= 12_000)
        ) {
          compacts.push({
            beforeCallId: prev.id,
            afterCallId: cur.id,
            beforeTokens: pAcct.totalInput,
            afterTokens: acct.totalInput,
            freedPct: Number(((1 - dropRatio) * 100).toFixed(1)),
          });
        } else if (
          acct.totalInput >= 4_000 &&
          pAcct.hitRate !== null &&
          acct.hitRate !== null &&
          (acct.cacheRead === 0 || pAcct.hitRate - acct.hitRate >= 0.4)
        ) {
          cacheCliffs.push({
            callId: cur.id,
            prevCallId: prev.id,
            prevHitRate: pAcct.hitRate,
            hitRate: acct.hitRate,
            gapMs: cur.ts_ms - (prev.ts_ms + Math.max(0, prev.duration_ms || 0)),
          });
        }
      }
    }

    const childSessions = childGroups.map((cg) => buildOneSession(cg.members, [], [], cg.parentCallId));
    let treeIn = totalIn;
    let treeOut = totalOut;
    for (const sc of [...sidecarNodes, ...branchTurns]) {
      const a = tokenAccounting(sc);
      treeIn += a.totalInput;
      treeOut += a.output;
    }
    for (const ch of childSessions) {
      treeIn += ch.treeTotalInputTokens;
      treeOut += ch.treeTotalOutputTokens;
    }

    const primaryModel = [...modelCnt.entries()].sort((a, b) => b[1] - a[1])[0]?.[0] || sorted[0]?.model || 'unknown';
    return {
      minCallId: sorted[0].id,
      maxCallId: sorted[sorted.length - 1].id,
      startTsMs: sorted[0].ts_ms,
      endTsMs: sorted[sorted.length - 1].ts_ms,
      processName: sorted[sorted.length - 1].process_name,
      pid: sorted[sorted.length - 1].pid,
      sessionRef: sorted.find((x) => x.session_ref)?.session_ref || null,
      primaryModel,
      parentCallId,
      firstPrompt,
      lastPrompt,
      mainTurns,
      branchTurns: branchTurns.map((b) => ({
        ...b,
        forkFromCallId: effectiveParent.get(b.id) ?? null,
        branchKind: b.has_user_turn && b.input_tokens > 0 ? 'btw' : 'retry_or_abort',
      })),
      sidecarTurns: [...sidecarNodes].sort((a, b) => a.ts_ms - b.ts_ms || a.id - b.id),
      childSessions,
      compacts,
      cacheCliffs,
      totalInputTokens: totalIn,
      totalOutputTokens: totalOut,
      weightedHitRate: totalIn > 0 ? totalCache / totalIn : null,
      peakInputTokens: peakInput,
      treeTotalInputTokens: treeIn,
      treeTotalOutputTokens: treeOut,
    };
  };

  const sessions = [];
  for (const [r, members] of rawClusters) {
    if (absorbedChildRoots.has(r)) continue;
    sessions.push(
      buildOneSession(members, sidecarsOfRoot.get(r) || [], childrenOfRoot.get(r) || [], null),
    );
  }
  return sessions.sort((a, b) => b.endTsMs - a.endTsMs || b.maxCallId - a.maxCallId);
}

// ─── 单轮完整上下文物化与大体积 Blob 解剖（自动配对 tc_ Path 与 inlineData） ──

export async function analyzeSingleCallFullContext(client, callId, topN = 15) {
  // 沿 /api/call-content/<id> 的 prev（chain_id / chain_m1 / prefix）回溯至前缀根并按 item_count 精确截断
  const chainSteps = [];
  let curId = Number(callId);
  let nextTruncateCount = null;
  const seen = new Set();
  const targetDetail = await client.fetchCallDetail(curId);

  while (curId && !seen.has(curId) && chainSteps.length < 400) {
    seen.add(curId);
    const cc = await client.fetchCallContent(curId);
    let deltaItems = (cc?.items || []).filter((it) => it.source === 'delta');
    if (nextTruncateCount !== null && nextTruncateCount >= 0 && nextTruncateCount < deltaItems.length) {
      deltaItems = deltaItems.slice(0, nextTruncateCount);
    }
    chainSteps.push({ id: curId, deltaItems });
    if (cc?.prev?.row_id) {
      curId = cc.prev.row_id;
      nextTruncateCount = typeof cc.prev.item_count === 'number' && cc.prev.item_count >= 0 ? cc.prev.item_count : null;
    } else {
      break;
    }
  }
  chainSteps.reverse();

  const materialized = [];
  for (const st of chainSteps) {
    for (const item of st.deltaItems) {
      materialized.push({ introCallId: st.id, cid: item.id, preloadedText: item.content });
    }
  }

  const tcByCallUid = new Map();
  const byType = new Map();
  const blockInfos = [];
  let totalBytes = 0;

  for (let pos = 0; pos < materialized.length; pos++) {
    const { introCallId, cid, preloadedText } = materialized[pos];
    const tp = cid.slice(0, 3);
    let rawText = typeof preloadedText === 'string' ? preloadedText : client.readBlobLocal(cid);
    if (rawText === null) {
      rawText = (await client.readBlobText(cid).catch(() => '')) || '';
    }
    const bytes = Buffer.byteLength(rawText, 'utf8');
    totalBytes += bytes;

    let category = tp;
    let toolName = '';
    let targetPath = '';
    let mediaInfo = null;
    let summary = '';

    if (tp === 'tc_') {
      try {
        const obj = JSON.parse(rawText);
        const fc = obj.functionCall || obj.function || obj;
        toolName = fc?.name || '';
        const uid = fc?.id || obj?.id || '';
        const args = typeof fc?.args === 'string' ? JSON.parse(fc.args) : (fc?.args || fc?.arguments || obj?.input || {});
        targetPath = args?.Path || args?.path || args?.file_path || (args?.CommandLine ? `cmd: ${String(args.CommandLine).slice(0, 90)}` : '');
        if (uid) tcByCallUid.set(uid, { toolName, args, targetPath });
        summary = `${toolName}(${targetPath || JSON.stringify(args).slice(0, 100)})`;
      } catch {
        summary = rawText.slice(0, 120);
      }
    } else if (tp === 'tr_') {
      const hasInline = rawText.includes('"inlineData"');
      try {
        const obj = JSON.parse(rawText);
        const fr = obj.functionResponse || obj;
        const uid = fr?.id || obj?.tool_use_id || '';
        toolName = fr?.name || '';
        const paired = uid ? tcByCallUid.get(uid) : null;
        if (paired) {
          if (!toolName) toolName = paired.toolName;
          targetPath = paired.targetPath;
        }
        if (hasInline) {
          const mimes = [...rawText.matchAll(/"mimeType"\s*:\s*"([^"]+)"/g)].map((m) => m[1]);
          const dataMatches = [...rawText.matchAll(/"data"\s*:\s*"([A-Za-z0-9+/=\r\n]+)"/g)];
          const b64Chars = dataMatches.reduce((acc, m) => acc + m[1].length, 0);
          const mimeMain = mimes[0] || 'binary';
          category = mimeMain.startsWith('video/') ? 'tr_(video)' : mimeMain.startsWith('image/') ? 'tr_(image)' : `tr_(${mimeMain})`;
          mediaInfo = { mime: mimeMain, count: dataMatches.length, b64Chars, approxRawBytes: Math.round((b64Chars * 3) / 4) };
          const outNote = fr?.response?.output ? String(fr.response.output).replace(/\s+/g, ' ').slice(0, 100) : '';
          summary = `${toolName || 'tool_result'} [${mimeMain} ×${dataMatches.length}, raw≈${fmtBytes(mediaInfo.approxRawBytes)}] ${targetPath ? `Path=${targetPath}` : ''} ${outNote}`.trim();
        } else {
          const outStr = JSON.stringify(fr?.response ?? obj).replace(/\s+/g, ' ');
          summary = `${toolName || 'tool_result'}${targetPath ? ` (${targetPath})` : ''}: ${outStr.slice(0, 130)}`;
        }
      } catch {
        summary = scrubLargeBase64(rawText).replace(/\s+/g, ' ').slice(0, 130);
      }
    } else if (tp === 'ur_') {
      const hasInline = rawText.includes('"inlineData"');
      const isCompact = rawText.includes('<CONTEXT_SUMMARY>');
      const clean = extractCleanUserPrompt(rawText);
      summary = isCompact
        ? '[<CONTEXT_SUMMARY> 会话历史截断压缩摘要]'
        : hasInline
          ? `[用户内联多媒体输入] ${clean.slice(0, 100)}`
          : clean.replace(/\s+/g, ' ').slice(0, 140) || scrubLargeBase64(rawText).replace(/\s+/g, ' ').slice(0, 140);
    } else {
      summary = scrubLargeBase64(rawText).replace(/\s+/g, ' ').slice(0, 140);
    }

    const prevStat = byType.get(category) || { category, count: 0, bytes: 0 };
    prevStat.count += 1;
    prevStat.bytes += bytes;
    byType.set(category, prevStat);

    blockInfos.push({
      pos,
      introCallId,
      isCurrentTurnDelta: introCallId === Number(callId),
      type: tp,
      category,
      contentId: cid,
      bytes,
      toolName: toolName || undefined,
      targetPath: targetPath || undefined,
      mediaInfo,
      summary,
    });
  }

  const sortedTop = [...blockInfos].sort((a, b) => b.bytes - a.bytes).slice(0, topN);
  const typeBreakdown = [...byType.values()].sort((a, b) => b.bytes - a.bytes);
  const currentDeltaBlocks = blockInfos.filter((b) => b.isCurrentTurnDelta);

  return {
    callId: Number(callId),
    model: targetDetail.model,
    processName: targetDetail.process_name,
    inputTokens: targetDetail.input_tokens,
    cacheRead: targetDetail.cache_read,
    wireReqBytes: targetDetail.wire_req_bytes ?? null,
    prefixChainCallIds: chainSteps.map((s) => s.id),
    totalBlocks: blockInfos.length,
    totalUncompressedBytes: totalBytes,
    currentTurnDeltaBlocks: currentDeltaBlocks.length,
    currentTurnDeltaBytes: currentDeltaBlocks.reduce((a, b) => a + b.bytes, 0),
    byCategory: typeBreakdown,
    topHeavyBlobs: sortedTop,
  };
}

// ─── CLI 命令分发与人类友好输出 ──────────────────────────────────────────────

function printHelp() {
  console.log(`LLM Inspector (LIS) 本机只读查询与会话分析工具 (Node 22+ 零依赖)

用法:
  node scripts/lis-query.mjs <command> [args] [options]

核心命令:
  status                         查看 :8642 在线状态、总调用范围与各被捕获进程摘要
  sessions [options]             无进程耦合还原会话拓扑列表（含 ↳子会话 / ⚙️旁路 / ⑂分叉 / 🗜️压缩）
  session <call_id> [options]    围绕指定 #ID 分析所属会话主干时间线及近 N 分钟内的旁路/分支情况
  anatomy <id | from..to>        解剖单轮全量上下文大 Blob（配对源文件路径）或选段区间新增 6 类字节占比
  cache-diff <call_id>           定位某轮缓存归零或命中率骤降根因（首变块 Diff / 5m TTL / 模型切换）
  calls [options]                按时间/区间/进程/模型/关键词检索调用记录表（含 L3 TTFT 与线上字节）
  call <call_id> [--chain]       展开单条调用（或加 --chain 回溯多轮对话链，自动折叠巨型 Base64）
  blob <content_id | sha256>     按需读取单个内容块或原始响应体（支持 --max-chars 与 --raw）
  stats [--hours 24]             按模型汇总指定时间窗内的调用量、Token 账单与缓存命中率

通用筛选参数:
  --minutes <N> / --hours <N>    限定最近 N 分钟 / N 小时（对 session <id> 表示围绕该调用前后 ±N 分钟）
  --from-id <id> --to-id <id>    限定调用主键 #ID 闭区间
  --process <name1,name2>        按进程名过滤（支持简名如 agy, codex, at，自动展开完整路径）
  --pid <pid>                    按精确进程 PID 过滤
  --model <model>                按模型名过滤
  --q <keyword>                  按提问内容 / 模型 / 标签 / #ID 搜索
  --limit <N>                    最大返回条数（默认 calls=30, nodes=2000）
  --top <N>                      anatomy 显示前 N 个巨型块（默认 15）
  --chain / --max-hops <N>       call 命令沿前驱链回溯多轮（默认最多 15 跳）
  --max-chars <N>                单块文本最大预览字符数（默认 800）
  --json                         输出纯 JSON 供脚本管道消费
`);
}

async function runCli() {
  const { values, positionals } = parseArgs({
    allowPositionals: true,
    options: {
      help: { type: 'boolean', short: 'h', default: false },
      json: { type: 'boolean', default: false },
      api: { type: 'string' },
      'data-dir': { type: 'string' },
      minutes: { type: 'string' },
      hours: { type: 'string' },
      'from-id': { type: 'string' },
      'to-id': { type: 'string' },
      before: { type: 'string' },
      process: { type: 'string' },
      pid: { type: 'string' },
      model: { type: 'string' },
      provider: { type: 'string' },
      q: { type: 'string' },
      limit: { type: 'string' },
      top: { type: 'string' },
      chain: { type: 'boolean', default: false },
      'max-hops': { type: 'string' },
      'max-chars': { type: 'string' },
      raw: { type: 'boolean', default: false },
    },
  });

  const cmd = positionals[0];
  if (values.help || !cmd) {
    printHelp();
    return;
  }

  const client = new LisClient({ apiUrl: values.api, dataDir: values['data-dir'] });
  const now = Date.now();
  const timeBounds = () => {
    if (values.minutes) return { fromMs: now - Number(values.minutes) * 60_000, toMs: now + 60_000 };
    if (values.hours) return { fromMs: now - Number(values.hours) * 3_600_000, toMs: now + 60_000 };
    return {};
  };

  if (cmd === 'status') {
    const st = await client.fetchStatus();
    if (values.json) {
      console.log(JSON.stringify(st, null, 2));
      return;
    }
    console.log(`模式: ${st.mode} | 接口: ${st.apiUrl} | 数据目录: ${st.dataDir}`);
    if (st.facets) {
      console.log(`全库范围: #${st.facets.min_id}..#${st.facets.max_id}（共 ${st.facets.total_calls} 条已识别 LLM 调用）`);
      console.log('\n按进程分布:');
      for (const p of (st.facets.processes || []).slice(0, 15)) {
        console.log(
          `  ${procShort(p.process_name).padEnd(20)} | ${String(p.calls).padStart(6)} 条 | #${p.min_id}..#${p.max_id} | 最近活跃 ${fmtTime(p.last_ts_ms, true)} | ${p.process_name}`,
        );
      }
    }
    return;
  }

  if (cmd === 'calls') {
    const tb = timeBounds();
    const rows = await client.fetchCalls({
      ...tb,
      fromId: values['from-id'] ? Number(values['from-id']) : undefined,
      toId: values['to-id'] ? Number(values['to-id']) : undefined,
      before: values.before ? Number(values.before) : undefined,
      process: values.process,
      pid: values.pid ? Number(values.pid) : undefined,
      model: values.model,
      provider: values.provider,
      q: values.q,
      limit: values.limit ? Number(values.limit) : 30,
    });
    if (values.json) {
      console.log(JSON.stringify(rows, null, 2));
      return;
    }
    console.log(`共返回 ${rows.length} 条调用:`);
    for (const r of rows) {
      const acct = tokenAccounting(r);
      const hitStr = acct.hitRate !== null ? `${(acct.hitRate * 100).toFixed(1)}%` : '—';
      const wireStr = r.wire_req_bytes ? fmtBytes(r.wire_req_bytes) : '—';
      console.log(
        `#${String(r.id).padEnd(6)} ${fmtTime(r.ts_ms, true)} | ${procShort(r.process_name).padEnd(12)} | ${String(r.model).padEnd(24)} | in=${fmtTokens(acct.totalInput).padStart(6)} hit=${hitStr.padStart(5)} out=${fmtTokens(acct.output).padStart(5)} | dur=${fmtMs(r.duration_ms).padStart(6)} ttft=${fmtMs(r.ttft_ms).padStart(6)} wire=${wireStr.padStart(9)} | ${r.stop_reason || r.completeness}`,
      );
    }
    return;
  }

  if (cmd === 'call') {
    const targetId = Number(positionals[1]);
    if (!targetId) throw new Error('请指定调用 ID，例如: call 22920');
    const maxChars = Number(values['max-chars']) || 800;
    const maxHops = values.chain ? (Number(values['max-hops']) || 15) : 1;

    const chain = [];
    let cur = targetId;
    const seen = new Set();
    while (cur && !seen.has(cur) && chain.length < maxHops) {
      seen.add(cur);
      const [meta, content] = await Promise.all([client.fetchCallDetail(cur), client.fetchCallContent(cur)]);
      chain.push({ meta, content });
      cur = values.chain && content?.prev?.row_id ? content.prev.row_id : null;
    }
    chain.reverse();

    if (values.json) {
      console.log(JSON.stringify(chain, null, 2));
      return;
    }

    for (const { meta, content } of chain) {
      const acct = tokenAccounting(meta);
      const thinkMs =
        meta.ttft_ms != null && meta.first_output_ms != null && meta.first_output_ms >= meta.ttft_ms
          ? meta.first_output_ms - meta.ttft_ms
          : null;
      console.log(
        `=== #${meta.id} [${fmtTime(meta.ts_ms, true)}] ${procShort(meta.process_name)} (PID ${meta.pid ?? '—'}) · ${meta.model} ===`,
      );
      console.log(
        `  Tokens : total_in=${acct.totalInput.toLocaleString()} (cache_read=${acct.cacheRead.toLocaleString()}, hit=${acct.hitRate !== null ? `${(acct.hitRate * 100).toFixed(1)}%` : '—'}) | out=${acct.output.toLocaleString()}`,
      );
      console.log(
        `  Timing : duration=${fmtMs(meta.duration_ms)} | ttft=${fmtMs(meta.ttft_ms)} | think=${fmtMs(thinkMs)} | wire_req=${meta.wire_req_bytes ? fmtBytes(meta.wire_req_bytes) : '—'} | session_ref=${meta.session_ref || '—'}`,
      );
      if (content?.prev) {
        console.log(`  Parent : #${content.prev.row_id} (via=${content.prev.via})`);
      }
      for (const it of content.items || []) {
        const clean = values.raw ? it.content : scrubLargeBase64(it.content);
        const flat = clean.replace(/\s+/g, ' ').trim();
        const snip = flat.length <= maxChars ? flat : `${flat.slice(0, maxChars)} …[+${flat.length - maxChars} chars]`;
        console.log(`  [${it.source}:${it.type}] (${it.id.slice(0, 20)}..) ${snip}`);
      }
      console.log('');
    }
    return;
  }

  if (cmd === 'sessions') {
    const tb = timeBounds();
    const nodes = await client.fetchAnalyticsNodes({
      ...tb,
      fromId: values['from-id'] ? Number(values['from-id']) : undefined,
      toId: values['to-id'] ? Number(values['to-id']) : undefined,
      process: values.process,
      pid: values.pid ? Number(values.pid) : undefined,
      model: values.model,
      limit: values.limit ? Number(values.limit) : 2000,
    });
    let sessions = buildPidBlindSessions(nodes);
    if (values.q) {
      const kw = values.q.toLowerCase();
      sessions = sessions.filter((s) =>
        [s.lastPrompt, s.firstPrompt, s.primaryModel, s.processName, `#${s.minCallId}`, `#${s.maxCallId}`]
          .filter(Boolean)
          .join(' ')
          .toLowerCase()
          .includes(kw),
      );
    }
    if (values.json) {
      console.log(JSON.stringify(sessions, null, 2));
      return;
    }
    console.log(`从 ${nodes.length} 条调用节点中还原出 ${sessions.length} 个顶层会话:\n`);
    for (const s of sessions) {
      const hitStr = s.weightedHitRate !== null ? `${(s.weightedHitRate * 100).toFixed(1)}%` : '—';
      const badges = [
        s.childSessions.length > 0 ? `↳${s.childSessions.length}子会话` : '',
        s.sidecarTurns.length > 0 ? `+${s.sidecarTurns.length}旁路` : '',
        s.branchTurns.length > 0 ? `⑂${s.branchTurns.length}分叉` : '',
        s.compacts.length > 0 ? `🗜️压×${s.compacts.length}` : '',
        s.cacheCliffs.length > 0 ? `⚡骤×${s.cacheCliffs.length}` : '',
      ]
        .filter(Boolean)
        .join(' ');
      const title = (s.lastPrompt || s.firstPrompt || '(无文本提问)').replace(/\s+/g, ' ').slice(0, 72);
      console.log(
        `• #${s.minCallId}..#${s.maxCallId} [${fmtTime(s.endTsMs, true)}] ${procShort(s.processName)} · ${s.primaryModel} | ${s.mainTurns.length} 轮 | ∑${fmtTokens(s.treeTotalInputTokens + s.treeTotalOutputTokens)} | 命中 ${hitStr} ${badges ? `| ${badges}` : ''}`,
      );
      console.log(`    提问: ${title}`);
      for (const [idx, ch] of s.childSessions.entries()) {
        console.log(
          `    ↳ 子会话 #${idx + 1}: #${ch.minCallId}..#${ch.maxCallId} (派生自 #${ch.parentCallId}) · ${ch.primaryModel} · ${ch.mainTurns.length} 轮 · ${(ch.firstPrompt || '').replace(/\s+/g, ' ').slice(0, 56)}`,
        );
      }
    }
    return;
  }

  if (cmd === 'session') {
    const targetId = Number(positionals[1]);
    if (!targetId) throw new Error('请指定调用 ID，例如: session 22920 --minutes 10');
    const detail = await client.fetchCallDetail(targetId);
    const winMin = Number(values.minutes) || 10;
    const winFromMs = detail.ts_ms - winMin * 60_000;
    const winToMs = detail.ts_ms + winMin * 60_000;

    // 拉取包含目标调用上下文的拓扑节点窗口（向前留足 1500 条裕量以完整还原百轮级长会话树）
    const nodes = await client.fetchAnalyticsNodes({
      fromId: Math.max(1, targetId - 1500),
      toId: targetId + 500,
      limit: 2500,
    });
    const sessions = buildPidBlindSessions(nodes);

    let ownerRoot = null;
    let ownerChild = null;
    for (const s of sessions) {
      const inRoot =
        s.mainTurns.some((t) => t.id === targetId) ||
        s.branchTurns.some((t) => t.id === targetId) ||
        s.sidecarTurns.some((t) => t.id === targetId);
      if (inRoot) {
        ownerRoot = s;
        break;
      }
      for (const ch of s.childSessions) {
        if (ch.mainTurns.some((t) => t.id === targetId) || ch.branchTurns.some((t) => t.id === targetId)) {
          ownerRoot = s;
          ownerChild = ch;
          break;
        }
      }
      if (ownerRoot) break;
    }

    const inWindow = (n) => n.ts_ms >= winFromMs && n.ts_ms <= winToMs;
    const concurrentOtherSessions = sessions.filter(
      (s) =>
        s !== ownerRoot &&
        (s.mainTurns.some(inWindow) || s.sidecarTurns.some(inWindow) || s.branchTurns.some(inWindow)),
    );

    if (values.json) {
      console.log(JSON.stringify({ targetId, windowMinutes: winMin, ownerRoot, ownerChild, concurrentOtherSessions }, null, 2));
      return;
    }

    if (!ownerRoot) {
      console.log(`未能在拓扑节点中定位 #${targetId}`);
      return;
    }

    console.log(
      `=== 目标 #${targetId} 所属会话 (#${ownerRoot.minCallId}..#${ownerRoot.maxCallId}) · ${procShort(ownerRoot.processName)} · ${ownerRoot.primaryModel} ===`,
    );
    console.log(
      `会话概况: 主线 ${ownerRoot.mainTurns.length} 轮 | 旁路 ${ownerRoot.sidecarTurns.length} | 分叉 ${ownerRoot.branchTurns.length} | 子会话 ${ownerRoot.childSessions.length} | 压缩 ${ownerRoot.compacts.length} | 整树 Tokens ∑${fmtTokens(ownerRoot.treeTotalInputTokens + ownerRoot.treeTotalOutputTokens)} | 命中率 ${ownerRoot.weightedHitRate !== null ? `${(ownerRoot.weightedHitRate * 100).toFixed(1)}%` : '—'}`,
    );
    if (ownerChild) {
      console.log(`当前 #${targetId} 位于其 ↳ 子会话 (#${ownerChild.minCallId}..#${ownerChild.maxCallId}, 派生自父轮 #${ownerChild.parentCallId})`);
    }

    const winMain = ownerRoot.mainTurns.filter(inWindow);
    const winSidecars = ownerRoot.sidecarTurns.filter(inWindow);
    const winBranches = ownerRoot.branchTurns.filter(inWindow);
    const winChildren = ownerRoot.childSessions.filter((ch) => ch.mainTurns.some(inWindow));

    console.log(`\n[1] ±${winMin} 分钟窗口内主线轮次 (${winMain.length} 轮):`);
    for (const t of winMain) {
      const acct = tokenAccounting(t);
      const mark = t.id === targetId ? ' ★' : '  ';
      const thinkMs = t.ttft_ms != null && t.first_output_ms != null && t.first_output_ms >= t.ttft_ms ? t.first_output_ms - t.ttft_ms : null;
      const qTxt = t.user_preview ? ` 💬 "${t.user_preview.replace(/\s+/g, ' ').slice(0, 64)}"` : '';
      console.log(
        `${mark} #${t.id} [${fmtTime(t.ts_ms)}] in=${fmtTokens(acct.totalInput).padStart(6)} hit=${(acct.hitRate !== null ? `${(acct.hitRate * 100).toFixed(1)}%` : '—').padStart(5)} out=${fmtTokens(acct.output).padStart(5)} | dur=${fmtMs(t.duration_ms).padStart(6)} ttft=${fmtMs(t.ttft_ms).padStart(6)} think=${fmtMs(thinkMs).padStart(6)} wire=${(t.wire_req_bytes ? fmtBytes(t.wire_req_bytes) : '—').padStart(9)} prev=#${t.prev_row_id ?? 'None'}(${t.prev_via ?? 'root'})${qTxt}`,
      );
    }

    console.log(`\n[2] 窗口内关联旁路 / 分叉 / 子会话:`);
    if (winSidecars.length === 0 && winBranches.length === 0 && winChildren.length === 0) {
      console.log('  • 该会话在此时间窗口内为纯线性单主干：0 旁路、0 分叉、0 子会话。');
    } else {
      for (const sc of winSidecars) {
        console.log(
          `  • ⚙️ 旁路 #${sc.id} [${fmtTime(sc.ts_ms)}] ${sc.model} (触发自 #${sc.causal_parent_id ?? '—'}) in=${fmtTokens(sc.input_tokens)} out=${fmtTokens(sc.output_tokens)} | ${(sc.user_preview || '').replace(/\s+/g, ' ').slice(0, 70)}`,
        );
      }
      for (const br of winBranches) {
        console.log(
          `  • ⑂ 分叉(${br.branchKind}) #${br.id} [${fmtTime(br.ts_ms)}] 分叉自 #${br.forkFromCallId ?? '—'} in=${fmtTokens(br.input_tokens)} out=${fmtTokens(br.output_tokens)} | ${(br.user_preview || '').replace(/\s+/g, ' ').slice(0, 70)}`,
        );
      }
      for (const ch of winChildren) {
        console.log(
          `  • ↳ 子会话 #${ch.minCallId}..#${ch.maxCallId} (派生自 #${ch.parentCallId}) ${ch.primaryModel} · ${ch.mainTurns.length} 轮 · ∑${fmtTokens(ch.totalInputTokens + ch.totalOutputTokens)} | ${(ch.firstPrompt || '').replace(/\s+/g, ' ').slice(0, 70)}`,
        );
      }
    }

    if (concurrentOtherSessions.length > 0) {
      console.log(`\n[3] 同时间窗口内并发的其他独立会话 (${concurrentOtherSessions.length} 个):`);
      for (const osess of concurrentOtherSessions) {
        const wTurns = osess.mainTurns.filter(inWindow);
        const wSc = osess.sidecarTurns.filter(inWindow);
        const wBr = osess.branchTurns.filter(inWindow);
        console.log(
          `  • #${osess.minCallId}..#${osess.maxCallId} (${procShort(osess.processName)} PID ${osess.pid ?? '—'} · ${osess.primaryModel}): 窗口内主线 ${wTurns.length} 轮, 旁路 ${wSc.length}, 分叉 ${wBr.length} | "${(osess.lastPrompt || osess.firstPrompt || '').replace(/\s+/g, ' ').slice(0, 55)}"`,
        );
      }
    }
    return;
  }

  if (cmd === 'anatomy') {
    const targetSpec = positionals[1];
    if (!targetSpec) throw new Error('请指定单条 #ID（如 22920）或区间（如 22916..22920）');
    const topN = Number(values.top) || 15;

    if (targetSpec.includes('..')) {
      const [a, b] = targetSpec.split('..').map((x) => Number(x.replace(/^#/, '')));
      const res = await client.fetchSliceAnatomy({ from_id: Math.min(a, b), to_id: Math.max(a, b) });
      if (values.json) {
        console.log(JSON.stringify(res, null, 2));
        return;
      }
      console.log(
        `=== 区间 #${Math.min(a, b)}..#${Math.max(a, b)} 新增 Blob 体积解剖 (${res.call_count} 次调用) ===`,
      );
      console.log(
        `新增块: ${fmtBytes(res.total_delta_bytes)} (${res.total_delta_blocks} 块) | 继承祖先前缀: ${fmtBytes(res.inherited_prefix_bytes)} (${res.inherited_prefix_blocks} 块) | 响应原始体: ${fmtBytes(res.response_blobs_bytes)}`,
      );
      console.log('\n按类型新增分布:');
      for (const t of res.by_type || []) {
        const pct = res.total_delta_bytes > 0 ? ((t.bytes / res.total_delta_bytes) * 100).toFixed(1) : '0.0';
        console.log(`  ${t.type_prefix.padEnd(8)} : ${String(t.count).padStart(4)} 块 | ${fmtBytes(t.bytes).padStart(10)} (${pct}%)`);
      }
      console.log(`\nTop ${Math.min(topN, (res.top_heavy_blobs || []).length)} 新增巨型块:`);
      for (const hb of (res.top_heavy_blobs || []).slice(0, topN)) {
        console.log(
          `  • ${fmtBytes(hb.bytes).padStart(10)} | 引入于 #${hb.introduced_at_call_id} | ${hb.content_id.slice(0, 22)}.. | ${scrubLargeBase64(hb.preview).replace(/\s+/g, ' ').slice(0, 110)}`,
        );
      }
      return;
    }

    const callId = Number(targetSpec.replace(/^#/, ''));
    const report = await analyzeSingleCallFullContext(client, callId, topN);
    if (values.json) {
      console.log(JSON.stringify(report, null, 2));
      return;
    }
    console.log(
      `=== 单轮全量上下文解剖 #${report.callId} (${procShort(report.processName)} · ${report.model}) ===`,
    );
    console.log(
      `物化前缀链: ${report.prefixChainCallIds.length} 跳 (#${report.prefixChainCallIds[0]}..#${report.callId}) | 总块数: ${report.totalBlocks} 块 | 未压缩总计: ${fmtBytes(report.totalUncompressedBytes)} | 线上实发: ${report.wireReqBytes ? fmtBytes(report.wireReqBytes) : '—'}`,
    );
    console.log(
      `当轮自身新增 (Delta): ${report.currentTurnDeltaBlocks} 块 (${fmtBytes(report.currentTurnDeltaBytes)}) | 继承历史前缀: ${report.totalBlocks - report.currentTurnDeltaBlocks} 块 (${fmtBytes(report.totalUncompressedBytes - report.currentTurnDeltaBytes)})`,
    );
    console.log('\n按内容类别字节占比:');
    for (const c of report.byCategory) {
      const pct = report.totalUncompressedBytes > 0 ? ((c.bytes / report.totalUncompressedBytes) * 100).toFixed(1) : '0.0';
      console.log(`  ${c.category.padEnd(14)} : ${String(c.count).padStart(4)} 块 | ${fmtBytes(c.bytes).padStart(10)} (${pct.padStart(5)}%)`);
    }
    console.log(`\nTop ${report.topHeavyBlobs.length} 巨型内容块 (自动配对源文件路径):`);
    for (const [idx, b] of report.topHeavyBlobs.entries()) {
      const tag = b.isCurrentTurnDelta ? '[当轮新增]' : `[继承#${b.introCallId}]`;
      console.log(
        `  [${String(idx + 1).padStart(2, '0')}] ${fmtBytes(b.bytes).padStart(10)} | pos=#${String(b.pos).padEnd(3)} ${tag} | ${b.contentId.slice(0, 22)}.. | ${b.summary.slice(0, 125)}`,
      );
    }
    return;
  }

  if (cmd === 'cache-diff') {
    const id = Number(positionals[1]);
    if (!id) throw new Error('请指定调用 ID，例如: cache-diff 22916');
    const diff = await client.fetchCacheDiff(id);
    if (values.json) {
      console.log(JSON.stringify(diff, null, 2));
      return;
    }
    console.log(`=== #${diff.call_id} 缓存前缀比对诊断 ===`);
    console.log(
      `前驱基准: ${diff.parent_call_id ? `#${diff.parent_call_id} (via=${diff.parent_via})` : '无前驱'} | 间隔 Δt: ${fmtMs(diff.gap_ms)} | 根因判定: ${diff.reason}`,
    );
    console.log(
      `共享一致前缀: ${diff.shared_prefix_blocks} 块 (上一轮共 ${diff.parent_block_count} 块 -> 本轮共 ${diff.current_block_count} 块)`,
    );
    if (diff.first_diff_index !== null && diff.first_diff_index !== undefined) {
      console.log(`首个变化位置: 第 #${diff.first_diff_index} 块 (${diff.block_type || '—'})`);
      console.log(`  上一轮块 (${diff.before_id?.slice(0, 22) || '—'}): ${(diff.before_preview || '').replace(/\s+/g, ' ').slice(0, 180)}`);
      console.log(`  本轮新块 (${diff.after_id?.slice(0, 22) || '—'}): ${(diff.after_preview || '').replace(/\s+/g, ' ').slice(0, 180)}`);
    }
    return;
  }

  if (cmd === 'blob') {
    const cid = positionals[1];
    if (!cid) throw new Error('请指定 content_id 或 64 位 SHA-256');
    const maxChars = Number(values['max-chars']) || 2000;
    const raw = await client.readBlobText(cid);
    if (raw === null) throw new Error(`未找到内容块: ${cid}`);
    const out = values.raw ? raw : scrubLargeBase64(raw);
    if (values.json) {
      console.log(JSON.stringify({ id: cid, totalBytes: Buffer.byteLength(raw, 'utf8'), content: out.slice(0, maxChars) }, null, 2));
      return;
    }
    console.log(`=== Blob ${cid} (原始大小 ${fmtBytes(Buffer.byteLength(raw, 'utf8'))}) ===`);
    console.log(out.length <= maxChars ? out : `${out.slice(0, maxChars)}\n…[已截断，剩余 ${out.length - maxChars} 字符，可调大 --max-chars]`);
    return;
  }

  if (cmd === 'stats') {
    const hrs = Number(values.hours) || 24;
    const fromMs = now - hrs * 3_600_000;
    const res = await client.fetchModelSummary(fromMs, now + 60_000);
    if (values.json) {
      console.log(JSON.stringify(res, null, 2));
      return;
    }
    const hitPct =
      res.cache_hit && res.cache_hit.denom > 0
        ? `${((res.cache_hit.num / res.cache_hit.denom) * 100).toFixed(1)}%`
        : '—';
    console.log(`=== 最近 ${hrs} 小时模型用量汇总 (整体加权缓存命中率: ${hitPct}) ===`);
    for (const r of res.rows || []) {
      const prov = r.providers || r.provider || '—';
      const rowHit = r.hit_denom > 0 ? `${((Number(r.cache_read || 0) / Number(r.hit_denom)) * 100).toFixed(1)}%` : '—';
      console.log(
        `  ${String(r.model).padEnd(28)} | ${String(prov).padEnd(18)} | ${String(r.calls).padStart(5)} 次 | in=${fmtTokens(r.input_tokens).padStart(7)} cache=${fmtTokens(r.cache_read).padStart(7)} hit=${rowHit.padStart(6)} out=${fmtTokens(r.output_tokens).padStart(7)} | avg=${fmtMs(r.avg_duration_ms).padStart(6)}`,
      );
    }
    return;
  }

  throw new Error(`未知子命令: ${cmd}（运行 --help 查看支持列表）`);
}

// 仅当作为主脚本直接执行时运行 CLI（用 realpathSync 兼容软链挂载的 Skill 目录，同时支持被其他模块安全 import）
const isMain = (() => {
  if (!process.argv[1]) return false;
  try {
    return fs.realpathSync(process.argv[1]) === fs.realpathSync(fileURLToPath(import.meta.url));
  } catch {
    return path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url));
  }
})();
if (isMain) {
  runCli().catch((err) => {
    console.error(`[lis-query error] ${err.message}`);
    process.exitCode = 1;
  });
}
