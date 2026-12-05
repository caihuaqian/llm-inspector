import type { CallRow, CallDetail, ProviderSummary, RangeStats } from './types'

/** 读面后端（inspector serve）。绝对地址：vite dev 与 Tauri 产物同源适用。 */
const API = 'http://127.0.0.1:8642'

export async function fetchCalls(limit = 50, before?: number): Promise<CallRow[]> {
  const b = before !== undefined ? `&before=${before}` : ''
  const r = await fetch(`${API}/api/calls?limit=${limit}${b}`)
  if (!r.ok) throw new Error(`calls: ${r.status}`)
  return r.json()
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

/** 44 号：范围统计（bucket × [fromMs, toMs) 半开，北京时间）。 */
export async function fetchStats(bucket: string, fromMs: number, toMs: number, signal?: AbortSignal): Promise<RangeStats> {
  const r = await fetch(`${API}/api/stats?bucket=${bucket}&from_ms=${fromMs}&to_ms=${toMs}`, { signal })
  if (!r.ok) throw new Error(`stats: ${r.status}`)
  return r.json()
}
