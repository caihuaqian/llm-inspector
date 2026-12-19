import i18n from './i18n'
import { UNRECORDED_MODEL_KEY } from './display'
import type {
  CallRow, CallDetail, CaTrustResp, DialectSourceResp, DialectsResp, MitmBypassConfig,
  MitmBypassResp, ModelSummaryResp, ProviderSummary, RangeStats, RoutesConfig, RoutesResp,
  RuntimeConfig, RuntimeConfigResp,
} from './types'

/** 读面后端（inspector serve）。运行时自适应：
 *  - Tauri 壳（macOS tauri:// 自定义协议 / Windows tauri.localhost）→ 绝对地址 8642；
 *  - 由 inspector serve 同源托管（http/https，含 vite dev 代理）→ 相对路径，端口随宿主。 */
const API =
  window.location.protocol.startsWith('http') && window.location.hostname !== 'tauri.localhost'
    ? ''
    : 'http://127.0.0.1:8642'

/** 47 号：服务端筛选（模型下钻不做客户端假筛选）。q = 服务端模糊搜索。 */
export interface CallQuery {
  before?: number
  model?: string
  from_ms?: number
  to_ms?: number
  q?: string
  models?: string[]
  providers?: string[]
}

function appendCallQuery(params: URLSearchParams, q: CallQuery) {
  if (q.before !== undefined) params.set('before', String(q.before))
  if (q.model) params.set('model', q.model)
  if (q.from_ms !== undefined) params.set('from_ms', String(q.from_ms))
  if (q.to_ms !== undefined) params.set('to_ms', String(q.to_ms))
  if (q.q) params.set('q', q.q)
  if (q.models && q.models.length > 0) {
    // 单选模型优先走旧版 serve 也支持的 model= 参数，避免未重启 serve 时过滤失效
    if (q.models.length === 1 && !q.model && q.models[0] !== UNRECORDED_MODEL_KEY) {
      params.set('model', q.models[0])
    } else {
      params.set('models', q.models.join(','))
    }
  }
  if (q.providers && q.providers.length > 0) params.set('providers', q.providers.join(','))
}

export async function fetchCalls(limit = 50, q: CallQuery = {}): Promise<CallRow[]> {
  const params = new URLSearchParams({ limit: String(limit) })
  appendCallQuery(params, q)
  const r = await fetch(`${API}/api/calls?${params}`)
  if (!r.ok) throw new Error(`calls: ${r.status}`)
  return r.json()
}

export async function fetchCallsCount(q: CallQuery = {}): Promise<number> {
  const params = new URLSearchParams()
  appendCallQuery(params, q)
  const r = await fetch(`${API}/api/calls-count?${params}`)
  if (!r.ok) throw new Error(`calls-count: ${r.status}`)
  return (await r.json()).count
}

export async function fetchDetail(id: number): Promise<CallDetail> {
  const r = await fetch(`${API}/api/calls/${id}`)
  if (!r.ok) throw new Error(`detail: ${r.status}`)
  return r.json()
}

export async function fetchSummary(fromMs?: number, toMs?: number, signal?: AbortSignal): Promise<ProviderSummary[]> {
  const qs = fromMs !== undefined && toMs !== undefined ? `?from_ms=${fromMs}&to_ms=${toMs}` : ''
  const r = await fetch(`${API}/api/summary${qs}`, { signal })
  if (!r.ok) throw new Error(`summary: ${r.status}`)
  return r.json()
}

/** v6：内容项（delta 展开 + 64 号 response 读时映射） */
export interface DeltaItem {
  id: string
  type: string
  content: string
  /** delta = 请求侧新增项；response = 响应映射项（本轮回答） */
  source?: 'delta' | 'response'
}

/** 65 号：链上前驱指针（前端增量回溯） */
export interface PrevPointer {
  row_id: number
  model: string
  ts_ms: number
  item_count: number
  /** 用量三件套（首页卡片同口径：总输入 = 逐行 hit_denom，命中 = cache_read / hit_denom） */
  input_tokens: number
  output_tokens: number
  cache_read: number
  /** 命中方式：chain_id（K=0）| chain_m1（K=1）| prefix（任意 K，68 号）。
   *  item_count 统一为截断后展示数——前端按"delta 侧取前 N 项"统一处理 */
  via: 'chain_id' | 'chain_m1' | 'prefix'
}

/** /api/call-content/<id> 响应：items + prev 可组合（取 prev.row_id 再调同端点走链） */
export interface CallContent {
  id: number
  items: DeltaItem[]
  prev: PrevPointer | null
}

export async function fetchCallContent(id: number): Promise<CallContent> {
    const r = await fetch(`${API}/api/call-content/${id}`)
    if (!r.ok) throw new Error(`call-content: ${r.status}`)
    return await r.json()
}

export async function fetchBlob(ref: string): Promise<string> {
  const r = await fetch(`${API}/api/blob/${ref}`)
  if (!r.ok) throw new Error(`blob: ${r.status}`)
  return r.text()
}

/** 69 号：未识别 LLM 调用（generic_calls 薄行） */
export interface GenericCallRow {
  id: number
  ts_ms: number
  host: string
  path: string
  method: string
  pid: number | null
  process_name: string | null
  model: string
  req_blob_ref: string | null
  resp_blob_ref: string | null
  req_bytes: number
  resp_bytes: number
}

export async function fetchGenericCalls(limit = 100): Promise<GenericCallRow[]> {
  const r = await fetch(`${API}/api/generic-calls?limit=${limit}`)
  if (!r.ok) throw new Error(`generic-calls: ${r.status}`)
  return r.json()
}

/** 69 号：FULL 采样文件（./samples，文件名含 ts/flow/host） */
export interface SampleFile {
  file: string
  ts_ms: number | null
  flow: number | null
  host: string | null
  size: number
}

export async function fetchUnknownSamples(): Promise<SampleFile[]> {
  const r = await fetch(`${API}/api/unknown-samples`)
  if (!r.ok) throw new Error(`unknown-samples: ${r.status}`)
  return r.json()
}

export async function fetchSampleFile(name: string): Promise<string> {
  const r = await fetch(`${API}/api/sample-file/${encodeURIComponent(name)}`)
  if (!r.ok) throw new Error(`sample-file: ${r.status}`)
  return r.text()
}

/** 71 号：流观测（扩展 2s 快照——活流 + 判定计数） */
export interface FlowBrief {
  flow: number
  req: number
  pid: number | null
  process: string | null
  dest: string
  phase: 'request' | 'response'
  req_bytes: number
  resp_bytes: number
  start_ms: number
}

export interface FlowStatus {
  ts_ms: number
  verdict: { seen: number; claimed: number; passed: number } | null
  /** 真实活流总数（不截断——堆积规模是 70 号 S1 的关键证据） */
  open_total?: number
  open_flows: FlowBrief[]   // 列表封顶 200 最新
}

export async function fetchFlowStatus(): Promise<FlowStatus> {
  const r = await fetch(`${API}/api/flow-status`)
  if (!r.ok) throw new Error(`flow-status: ${r.status}`)
  return r.json()
}

/** SSE live：新调用推流。返回清理函数。 */
export function subscribeCalls(onCall: (c: CallRow) => void, onState?: (up: boolean) => void): () => void {
  // 2026-12-14 修复：此前硬编码 127.0.0.1:8642——serve 托管（如 :18081 隧道）场景下
  // 会错连到"查看者本机"的 serve，推送与页面数据源分裂。现随 API base 走相对路径；
  // 仅 vite dev（dev proxy 会缓冲 event-stream）直连 8642；不写死端口（5173/5174 均生效）
  const url = import.meta.env.DEV ? 'http://127.0.0.1:8642/api/events' : `${API}/api/events`
  const es = new EventSource(url)
  es.addEventListener('call', (e) => {
    try { onCall(JSON.parse((e as MessageEvent).data)) } catch { /* 忽略坏帧 */ }
  })
  es.onopen = () => onState?.(true)
  es.onerror = () => onState?.(false)
  return () => es.close()
}

/** 44 号：范围统计（bucket × [fromMs, toMs) 半开，北京时间）。
 * 47 号：dim = provider | model（序列维度）。 */
export async function fetchStats(bucket: string, fromMs: number, toMs: number, dim: 'provider' | 'model' = 'provider', signal?: AbortSignal): Promise<RangeStats> {
  const r = await fetch(`${API}/api/stats?bucket=${bucket}&from_ms=${fromMs}&to_ms=${toMs}&dim=${dim}`, { signal })
  if (!r.ok) throw new Error(`stats: ${r.status}`)
  return r.json()
}

/** 47 号 B：模型汇总表 + 命中率口径（同范围；不传则全库）。 */
export async function fetchModelSummary(fromMs?: number, toMs?: number, signal?: AbortSignal): Promise<ModelSummaryResp> {
  const qs = fromMs !== undefined && toMs !== undefined ? `?from_ms=${fromMs}&to_ms=${toMs}` : ''
  const r = await fetch(`${API}/api/model-summary${qs}`, { signal })
  if (!r.ok) throw new Error(`model-summary: ${r.status}`)
  return r.json()
}

/** 48 号：运行配置（读回 = 已保存 + 实际生效两份）。 */
export async function fetchRuntimeConfig(): Promise<RuntimeConfigResp> {
  const r = await fetch(`${API}/api/runtime-config`)
  if (!r.ok) throw new Error(`runtime-config: ${r.status}`)
  return r.json()
}

export async function putRuntimeConfig(cfg: RuntimeConfig): Promise<{ ok: boolean; error?: string }> {
  try {
    const r = await fetch(`${API}/api/runtime-config`, {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(cfg),
    })
    if (r.ok) return { ok: true }
    const detail = await r.text().catch(() => '')
    return { ok: false, error: detail || `HTTP ${r.status}` }
  } catch (e) {
    // 网络/CORS 预检失败等——如实返回错误（不让按钮卡 loading）
    return { ok: false, error: i18n.t('errors.notReachedServe', { error: e instanceof Error ? e.message : String(e) }) }
  }
}

/** 107 号：协议分流路由表（已保存 + 宿主回执）。 */
export async function fetchRoutes(): Promise<RoutesResp> {
  const r = await fetch(`${API}/api/routes`)
  if (!r.ok) throw new Error(`routes: ${r.status}`)
  return r.json()
}

async function send(method: 'PUT' | 'POST', path: string, body?: unknown): Promise<{ ok: boolean; error?: string }> {
  try {
    const r = await fetch(`${API}${path}`, body === undefined
      ? { method }
      : { method, headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) })
    if (r.ok) return { ok: true }
    const detail = await r.text().catch(() => '')
    return { ok: false, error: detail || `HTTP ${r.status}` }
  } catch (e) {
    return { ok: false, error: i18n.t('errors.notReachedServe', { error: e instanceof Error ? e.message : String(e) }) }
  }
}

export const putRoutes = (cfg: RoutesConfig) => send('PUT', '/api/routes', cfg)
export const resetRoutes = () => send('POST', '/api/routes/reset')
/** 请宿主换掉某个方言的引擎（源码没变也换；在途会话按原版本收尾） */
export const reloadDialect = (id: string) => send('POST', `/api/dialects/${encodeURIComponent(id)}/reload`)

/** 123 号：TLS 免解密绕过配置与实时自动熔断快照 */
export async function fetchMitmBypass(): Promise<MitmBypassResp> {
  const r = await fetch(`${API}/api/mitm-bypass`)
  if (!r.ok) throw new Error(`mitm-bypass: ${r.status}`)
  return r.json()
}

export const putMitmBypass = (cfg: MitmBypassConfig) => send('PUT', '/api/mitm-bypass', cfg)
export const clearAutoMitmBypass = () => send('POST', '/api/mitm-bypass/clear-auto')

/** 125 号：方言插件包管理（列表 / 导入 .zip / 源码查看 / 卸载） */
export async function fetchDialects(): Promise<DialectsResp> {
  const r = await fetch(`${API}/api/dialects`)
  if (!r.ok) throw new Error(`dialects: ${r.status}`)
  return r.json()
}

export async function importDialectZip(file: File): Promise<{
  ok: boolean
  id?: string
  name?: string
  version?: string
  upgraded?: boolean
  error?: string
}> {
  try {
    const buf = await file.arrayBuffer()
    const r = await fetch(`${API}/api/dialects/import`, {
      method: 'POST',
      headers: { 'content-type': 'application/zip' },
      body: buf,
    })
    const data = await r.json().catch(() => ({}))
    if (r.ok) return { ok: true, ...data }
    return { ok: false, error: data.error || `HTTP ${r.status}` }
  } catch (e) {
    return { ok: false, error: i18n.t('errors.uploadFailed', { error: e instanceof Error ? e.message : String(e) }) }
  }
}

export async function deleteDialect(id: string): Promise<{ ok: boolean; error?: string }> {
  try {
    const r = await fetch(`${API}/api/dialects/${encodeURIComponent(id)}`, { method: 'DELETE' })
    if (r.ok) return { ok: true }
    const data = await r.json().catch(() => ({}))
    return { ok: false, error: data.error || `HTTP ${r.status}` }
  } catch (e) {
    return { ok: false, error: i18n.t('errors.requestFailed', { error: e instanceof Error ? e.message : String(e) }) }
  }
}

export async function fetchDialectSource(id: string): Promise<DialectSourceResp> {
  const r = await fetch(`${API}/api/dialects/${encodeURIComponent(id)}/source`)
  if (!r.ok) {
    const data = await r.json().catch(() => ({}))
    throw new Error(data.error || `HTTP ${r.status}`)
  }
  return r.json()
}

/** 126 号：本地根证书与 Node/Electron 桌面环境（NODE_EXTRA_CA_CERTS） */
export async function fetchCaTrust(): Promise<CaTrustResp> {
  const r = await fetch(`${API}/api/ca-trust`)
  if (!r.ok) throw new Error(`ca-trust: ${r.status}`)
  return r.json()
}

export async function setSystemCaTrust(trusted: boolean): Promise<{ ok: boolean; data?: CaTrustResp; error?: string }> {
  try {
    const r = await fetch(`${API}/api/ca-trust/system`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ trusted }),
    })
    const json = await r.json().catch(() => ({}))
    if (r.ok) return { ok: true, data: json as CaTrustResp }
    return { ok: false, error: json.error || `HTTP ${r.status}` }
  } catch (e) {
    return { ok: false, error: i18n.t('errors.requestFailed', { error: e instanceof Error ? e.message : String(e) }) }
  }
}

export async function setNodeCaEnv(enabled: boolean): Promise<{ ok: boolean; data?: CaTrustResp; error?: string }> {
  try {
    const r = await fetch(`${API}/api/ca-trust/node-env`, {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ enabled }),
    })
    const json = await r.json().catch(() => ({}))
    if (r.ok) return { ok: true, data: json as CaTrustResp }
    return { ok: false, error: json.error || `HTTP ${r.status}` }
  } catch (e) {
    return { ok: false, error: i18n.t('errors.requestFailed', { error: e instanceof Error ? e.message : String(e) }) }
  }
}
