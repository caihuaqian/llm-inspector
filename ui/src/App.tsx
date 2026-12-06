import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { Alert, Button, Input, Segmented, Select } from 'antd'
import { AppstoreOutlined, BarChartOutlined, ReloadOutlined, SafetyCertificateOutlined, SearchOutlined } from '@ant-design/icons'
import { fetchCalls, fetchCallsCount, fetchDetail, fetchSummary, fetchBlob, subscribeCalls } from './api'

/** 每批拉取条数（20/页 × 5 页） */
const PAGE_BATCH = 100

/** 47 号：hash → 视图（#stats/#settings 归一化） */
function hashView(hash: string): 'calls' | 'dash' | 'settings' {
  if (hash.startsWith('#stats')) return 'dash'
  if (hash.startsWith('#settings')) return 'settings'
  return 'calls'
}

/** 47 号：#calls?model=&from_ms=&to_ms= → 模型下钻筛选（来自统计页「查看调用」） */
function hashDrill(hash: string): { model: string; from: number; to: number } | null {
  if (!hash.startsWith('#calls?')) return null
  const q = new URLSearchParams(hash.slice('#calls?'.length))
  const model = q.get('model')
  const from = Number(q.get('from_ms'))
  const to = Number(q.get('to_ms'))
  if (!model || !Number.isFinite(from) || !Number.isFinite(to)) return null
  return { model, from, to }
}

/** 当前页数据切片（antd 异步分页模式：dataSource=单页，total=总数） */
function pageSlice(rows: CallRow[], page: number, size = 20): CallRow[] {
  return rows.slice((page - 1) * size, page * size)
}

const RANGE_LABEL: Record<string, string> = {
  month: '近一个月', '3m': '近三个月', '6m': '近六个月', year: '近一年', all: '全部',
}

/** 44 号追加：窗口 → [from, to)（北京时间本月起算；all = undefined） */
function summaryRange(mode: 'month' | '3m' | '6m' | 'year' | 'all'): [number | undefined, number | undefined] {
  if (mode === 'all') return [undefined, undefined]
  const now = Date.now()
  const dayMs = 86_400_000
  const days = mode === 'month' ? 30 : mode === '3m' ? 90 : mode === '6m' ? 182 : 365
  return [now - days * dayMs, undefined] // 开区间起点；终点不设（到最新）
}
import type { CallRow, CallDetail, ProviderSummary } from './types'
import { CallTable } from './CallTable'
import { CallDetailDrawer } from './CallDetailDrawer'
import { ConnectionStatus, Metrics, Sidebar } from './WorkspaceChrome'
import type { WorkspaceView } from './WorkspaceChrome'
import { providerInfo } from './display'
import { Dashboard } from './Dashboard'
import { SettingsView } from './SettingsView'
import './App.css'

export default function App() {
  const [calls, setCalls] = useState<CallRow[]>([])
  const [summary, setSummary] = useState<ProviderSummary[]>([])
  const [loading, setLoading] = useState(true)
  const [refreshing, setRefreshing] = useState(false)
  const [refreshKey, setRefreshKey] = useState(0)
  // 44 号追加：调用记录页四卡片时间窗（默认本月；北京时间日历）
  const [rangeMode, setRangeMode] = useState<'month' | '3m' | '6m' | 'year' | 'all'>('month')
  const [page, setPage] = useState(1)
  const [loadingMore, setLoadingMore] = useState(false)
  const [hasMore, setHasMore] = useState(true)
  const [error, setError] = useState('')
  const [live, setLive] = useState(false)
  // 44 号 §五.五：#calls/#stats 直达 + 切换同步 + 前进/后退导航
  const viewFromHash = (): WorkspaceView =>
    hashView(window.location.hash) // 未知 hash 归一化为默认
  const [view, setView] = useState<WorkspaceView>(viewFromHash)
  // 47 号：模型下钻（服务端筛选；hash 可直达）
  const [drill, setDrill] = useState<{ model: string; from: number; to: number } | null>(() => hashDrill(window.location.hash))
  useEffect(() => {
    const onHash = () => {
      setView(viewFromHash())
      setDrill(hashDrill(window.location.hash))
    }
    window.addEventListener('hashchange', onHash)
    return () => window.removeEventListener('hashchange', onHash)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])
  const changeView = (v: WorkspaceView) => {
    setView(v)
    window.location.hash = v === 'dash' ? '#stats' : v === 'settings' ? '#settings' : '#calls'
  }
  /** 统计页「查看调用」下钻：切到调用页并带模型+范围筛选（服务端查询） */
  const drillDown = (model: string, from: number, to: number) => {
    setDrill({ model, from, to })
    setView('calls')
    window.location.hash = `#calls?model=${encodeURIComponent(model)}&from_ms=${from}&to_ms=${to}`
  }
  const clearDrill = () => {
    setDrill(null)
    window.location.hash = '#calls'
  }
  const [onlyLlm, setOnlyLlm] = useState(true)
  const [query, setQuery] = useState('')
  const [provider, setProvider] = useState('all')
  const [detail, setDetail] = useState<CallDetail | null>(null)
  const [detailOpen, setDetailOpen] = useState(false)
  const [detailLoading, setDetailLoading] = useState(false)
  const [detailError, setDetailError] = useState('')
  const [reqJson, setReqJson] = useState('')
  const [respJson, setRespJson] = useState('')
  const detailRequest = useRef(0)

  const [drillTotal, setDrillTotal] = useState(0)
  const refresh = useCallback(async () => {
    setRefreshing(true)
    try {
      const [c, s] = await Promise.all([
        drill ? fetchCalls(80, { model: drill.model, from_ms: drill.from, to_ms: drill.to }) : fetchCalls(80),
        fetchSummary(...summaryRange(rangeMode)),
      ])
      setCalls(c)
      setHasMore(c.length >= 80) // 满页即可能还有更早的
      setSummary(s)
      if (drill) void fetchCallsCount({ model: drill.model, from_ms: drill.from, to_ms: drill.to }).then(setDrillTotal).catch(() => setDrillTotal(c.length))
      setRefreshKey((key) => key + 1)
      setError('')
    } catch {
      setError('暂时无法读取记录，请确认本地 Inspector 服务已启动后重试。')
    } finally {
      setLoading(false)
      setRefreshing(false)
    }
  }, [drill])

  const loadMore = useCallback(async (): Promise<boolean> => {
    if (loadingMore || calls.length === 0) return false
    setLoadingMore(true)
    let got = false
    try {
      const before = calls[calls.length - 1].id
      const older = drill
        ? await fetchCalls(PAGE_BATCH, { before, model: drill.model, from_ms: drill.from, to_ms: drill.to })
        : await fetchCalls(PAGE_BATCH, { before })
      setCalls((prev) => {
        const seen = new Set(prev.map((r) => r.id))
        return [...prev, ...older.filter((r) => !seen.has(r.id))]
      })
      setHasMore(older.length >= PAGE_BATCH)
      got = older.length > 0
    } catch { /* 网络闪断：保留现状，可重点 */ } finally { setLoadingMore(false) }
    return got
  }, [calls, loadingMore, drill])

  /** 翻页驱动（44 号追加）：目标页超出已加载 → 补拉批次直到覆盖，再翻页 */
  const changePage = useCallback(async (p: number) => {
    const PAGE = 20
    const need = p * PAGE
    let guard = 0
    while (calls.length < need && hasMore && guard++ < 50) {
      const ok = await loadMore()
      if (!ok) break
    }
    setPage(p)
  }, [calls.length, hasMore, loadMore])

  const changePageSync = useCallback((p: number) => { void changePage(p) }, [changePage])

  useEffect(() => { setPage(1) }, [rangeMode, refreshKey])
  useEffect(() => {
    void refresh()
    return subscribeCalls((call) => {
      setCalls((prev) => [call, ...prev.filter((row) => row.id !== call.id)].slice(0, 200))
      setSummary((prev) => {
        const existing = prev.find((item) => item.provider === call.provider)
        if (!existing) return [...prev, {
          provider: call.provider, calls: 1, input_tokens: call.input_tokens,
          output_tokens: call.output_tokens, cache_read: call.cache_read, avg_duration_ms: call.duration_ms,
        }]
        return prev.map((item) => item.provider !== call.provider ? item : {
          ...item, calls: item.calls + 1,
          input_tokens: item.input_tokens + call.input_tokens,
          output_tokens: item.output_tokens + call.output_tokens,
          cache_read: item.cache_read + call.cache_read,
          avg_duration_ms: (item.avg_duration_ms * item.calls + call.duration_ms) / (item.calls + 1),
        })
      })
    }, setLive)
  }, [refresh])

  const openDetail = useCallback(async (id: number) => {
    const current = ++detailRequest.current
    setDetailOpen(true)
    setDetailLoading(true)
    setDetail(null)
    setDetailError('')
    setReqJson('')
    setRespJson('')
    try {
      const data = await fetchDetail(id)
      const [request, response] = await Promise.all([
        data.request_blob_ref ? fetchBlob(data.request_blob_ref).catch(() => '请求体读取失败，请稍后重试。') : '',
        data.response_blob_ref ? fetchBlob(data.response_blob_ref).catch(() => '响应体读取失败，请稍后重试。') : '',
      ])
      if (current !== detailRequest.current) return
      setDetail(data)
      setReqJson(request)
      setRespJson(response)
    } catch {
      if (current === detailRequest.current) setDetailError('调用详情读取失败，请关闭后重试。')
    } finally {
      if (current === detailRequest.current) setDetailLoading(false)
    }
  }, [])

  const totals = useMemo(() => summary.filter((s) => s.provider !== 'Unknown').reduce(
    (acc, item) => ({
      calls: acc.calls + item.calls, inTok: acc.inTok + item.input_tokens,
      outTok: acc.outTok + item.output_tokens, cache: acc.cache + item.cache_read,
    }), { calls: 0, inTok: 0, outTok: 0, cache: 0 },
  ), [summary])

  const visibleCalls = useMemo(() => {
    const needle = query.trim().toLowerCase()
    return calls.filter((call) => {
      if (onlyLlm && call.provider === 'Unknown') return false
      if (provider !== 'all' && call.provider !== provider) return false
      const info = providerInfo(call.provider)
      return !needle || [call.model, call.process_name, call.provider, info.name, info.protocol, call.pid]
        .some((value) => String(value ?? '').toLowerCase().includes(needle))
    })
  }, [calls, onlyLlm, query, provider])
  const filtered = query.trim() !== '' || provider !== 'all' || !onlyLlm || drill !== null

  const providerOptions = useMemo(() => [
    { value: 'all', label: '全部协议' },
    ...[...new Set(calls.map((call) => call.provider))].sort().map((value) => ({
      value, label: `${providerInfo(value).name} · ${providerInfo(value).protocol}`,
    })),
  ], [calls])

  return (
    <div className="app">
      <Sidebar view={view} onChange={changeView} />
      <div className="workspace">
        <header className="workspace-topbar">
          <div className="breadcrumb"><span>工作空间</span><span className="breadcrumb-divider">/</span><strong>{view === 'calls' ? '调用记录' : view === 'dash' ? '用量统计' : '运行设置'}</strong></div>
          <div className="topbar-status"><span className="local-only"><SafetyCertificateOutlined />仅本机</span><ConnectionStatus live={live} /></div>
        </header>
        <main className="workspace-content">
          {view === 'calls' && <section className="page-heading">
            <div><div className="eyebrow">LLM OBSERVABILITY</div><h1>调用记录</h1>
              <p>查看每一次模型调用，读懂请求、响应与用量。</p></div>
            <Button className="refresh-button" icon={<ReloadOutlined />} loading={refreshing} onClick={() => void refresh()}>刷新数据</Button>
          </section>}
          {error && <Alert className="service-alert" type="warning" showIcon title={error} />}
          {view === 'calls' && <>
            <div className="dash-controls" style={{ marginBottom: 14 }}>
              <Segmented value={rangeMode} onChange={(v) => setRangeMode(v as typeof rangeMode)}
                options={[
                  { label: '本月', value: 'month' }, { label: '近3月', value: '3m' },
                  { label: '近6月', value: '6m' }, { label: '近1年', value: 'year' },
                  { label: '全部', value: 'all' },
                ]} />
              <span className="dash-range">时间窗内的调用量</span>
            </div>
            <Metrics totals={totals} />
          </>}
          {view === 'settings' ? <SettingsView /> : view === 'dash' ? <Dashboard refreshKey={refreshKey} onDrillDown={drillDown} /> : <section className="calls-panel" aria-label="调用列表">
            <div className="panel-heading"><div className="panel-title"><AppstoreOutlined /><h2>{drill ? '模型筛选' : RANGE_LABEL[rangeMode]} 调用</h2><span className="count-badge">{totals.calls}</span></div>
              <span className="panel-hint">点击记录查看详情</span></div>
            {drill && (
              <Alert className="drill-banner" type="info" showIcon closable onClose={clearDrill}
                title={`模型筛选：${drill.model} · ${new Date(drill.from).toLocaleDateString('zh-CN')} ~ ${new Date(drill.to).toLocaleDateString('zh-CN')}（服务端筛选，共 ${drillTotal} 条）`} />
            )}
            <div className="list-toolbar">
              <Input className="call-search" aria-label="搜索调用" prefix={<SearchOutlined />} placeholder="搜索模型、进程或协议…" allowClear value={query} onChange={(event) => setQuery(event.target.value)} />
              <div className="list-filters">
                <Select aria-label="按协议筛选" value={provider} onChange={setProvider} options={providerOptions} popupMatchSelectWidth={280} />
                <Segmented aria-label="记录范围" value={onlyLlm ? 'llm' : 'all'} onChange={(value) => setOnlyLlm(value === 'llm')}
                  options={[{ label: 'LLM 调用', value: 'llm' }, { label: '全部记录', value: 'all' }]} />
              </div>
            </div>
            <CallTable calls={pageSlice(visibleCalls, page)} loading={loading} onOpen={(id) => void openDetail(id)}
                page={page} total={filtered ? visibleCalls.length : totals.calls} onPageChange={changePageSync} />
            {!loading && calls.length === 0 && !error && <p className="capture-hint">启动 capture 后发起一次模型调用，记录会自动出现在这里。</p>}
            <div className="panel-footer"><span><span className={live ? 'footer-dot connected' : 'footer-dot'} />{live ? '新调用自动更新' : '等待实时连接'}</span>
              <span>时间为本地时间 · 用量单位为 tokens</span></div>
          </section>}
          <footer className="workspace-footer"><span>LLM Inspector</span><span><BarChartOutlined />观察调用，理解上下文。</span></footer>
        </main>
      </div>
      <CallDetailDrawer open={detailOpen} detail={detail} loading={detailLoading} error={detailError} request={reqJson} response={respJson}
        onClose={() => { detailRequest.current++; setDetailOpen(false) }} />
    </div>
  )
}
