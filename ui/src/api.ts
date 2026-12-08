import type { CallRow, CallDetail, ProviderSummary, RangeStats, ModelSummaryResp, RuntimeConfigResp, RuntimeConfig } from './types'

/** 读面后端（inspector serve）。绝对地址：vite dev 与 Tauri 产物同源适用。 */
const API = 'http://127.0.0.1:8642'

/** 47 号：服务端筛选（模型下钻不做客户端假筛选）。 */
export interface CallQuery {
  before?: number
  model?: string
  from_ms?: number
  to_ms?: number
}

export async function fetchCalls(limit = 50, q: CallQuery = {}): Promise<CallRow[]> {
  const params = new URLSearchParams({ limit: String(limit) })
  if (q.before !== undefined) params.set('before', String(q.before))
  if (q.model) params.set('model', q.model)
  if (q.from_ms !== undefined) params.set('from_ms', String(q.from_ms))
  if (q.to_ms !== undefined) params.set('to_ms', String(q.to_ms))
  const r = await fetch(`${API}/api/calls?${params}`)
  if (!r.ok) throw new Error(`calls: ${r.status}`)
  return r.json()
}

export async function fetchCallsCount(q: CallQuery = {}): Promise<number> {
  const params = new URLSearchParams()
  if (q.model) params.set('model', q.model)
  if (q.from_ms !== undefined) params.set('from_ms', String(q.from_ms))
  if (q.to_ms !== undefined) params.set('to_ms', String(q.to_ms))
  const r = await fetch(`${API}/api/calls-count?${params}`)
  if (!r.ok) throw new Error(`calls-count: ${r.status}`)
  return (await r.json()).count
}

export async function fetchDetail(id: number): Promise<CallDetail> {
  const r = await fetch(`${API}/api/calls/${id}`)
  if (!r.ok) throw new Error(`detail: ${r.status}`)
  return r.json()
}

export async function fetchSummary(fromMs?: number, toMs?: number): Promise<ProviderSummary[]> {
  const qs = fromMs !== undefined && toMs !== undefined ? `?from_ms=${fromMs}&to_ms=${toMs}` : ''
  const r = await fetch(`${API}/api/summary${qs}`)
  if (!r.ok) throw new Error(`summary: ${r.status}`)
  return r.json()
}

export async function fetchBlob(ref: string): Promise<string> {
  const r = await fetch(`${API}/api/blob/${ref}`)
  if (!r.ok) throw new Error(`blob: ${r.status}`)
  return r.text()
}

/** SSE live：新调用推流。返回清理函数。 */
export function subscribeCalls(onCall: (c: CallRow) => void, onState?: (up: boolean) => void): () => void {
  // SSE 直连 serve（vite 代理会缓冲 event-stream）
  const es = new EventSource('http://127.0.0.1:8642/api/events')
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

/** 47 号 B：模型汇总表 + 命中率口径（同范围）。 */
export async function fetchModelSummary(fromMs: number, toMs: number, signal?: AbortSignal): Promise<ModelSummaryResp> {
  const r = await fetch(`${API}/api/model-summary?from_ms=${fromMs}&to_ms=${toMs}`, { signal })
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
    return { ok: false, error: `请求未到达 serve：${e instanceof Error ? e.message : String(e)}` }
  }
}

/** 48 号：请求重载某插件（文件通道，实际执行在扩展进程的 watcher）。 */
export async function reloadPlugin(id: string): Promise<{ ok: boolean; error?: string }> {
  try {
    const r = await fetch(`${API}/api/plugins/${encodeURIComponent(id)}/reload`, { method: 'POST' })
    if (r.ok) return { ok: true }
    const detail = await r.text().catch(() => '')
    return { ok: false, error: detail || `HTTP ${r.status}` }
  } catch (e) {
    return { ok: false, error: `请求未到达 serve：${e instanceof Error ? e.message : String(e)}` }
  }
}
