import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { Alert, Button, Input, Segmented } from 'antd'
import { AppstoreOutlined, BarChartOutlined, NodeIndexOutlined, ReloadOutlined, SafetyCertificateOutlined, SearchOutlined } from '@ant-design/icons'
import { useTranslation } from 'react-i18next'
import { fetchCalls, fetchCallsCount, fetchDetail, fetchModelSummary, fetchStats, fetchSummary, fetchBlob, fetchCallContent, subscribeCalls } from './api'

/** 每批拉取条数（20/页 × 5 页） */
const PAGE_BATCH = 100

/** 47 号 / 144 号：hash → 视图（#analytics/#stats/#settings/#flows 归一化） */
function hashView(hash: string): 'calls' | 'analytics' | 'dash' | 'settings' | 'flows' {
  if (hash.startsWith('#analytics')) return 'analytics'
  if (hash.startsWith('#stats')) return 'dash'
  if (hash.startsWith('#settings')) return 'settings'
  if (hash.startsWith('#flows')) return 'flows'
  return 'calls'
}

/** 144 号：#analytics?from_id=&to_id=&process= → 选段直达参数 */
function hashAnalyticsSeed(hash: string): AnalyticsJumpSeed | null {
  if (!hash.startsWith('#analytics?')) return null
  const q = new URLSearchParams(hash.slice('#analytics?'.length))
  const f = q.get('from_id')
  const t = q.get('to_id')
  const proc = q.get('process')
  const fromId = f && Number.isFinite(Number(f)) ? Number(f) : undefined
  const toId = t && Number.isFinite(Number(t)) ? Number(t) : undefined
  const processes = proc ? proc.split(',').filter(Boolean) : undefined
  if (fromId === undefined && toId === undefined && (!processes || processes.length === 0)) return null
  return { fromId, toId, processes, nonce: Date.now() }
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

import type { CallRow, CallDetail, ModelSummary, ProviderSummary, CallContent, RangeStats } from './types'
import { CallTable } from './CallTable'
import { CallDetailDrawer } from './CallDetailDrawer'
import { ConnectionStatus, Sidebar, UsageCards } from './WorkspaceChrome'
import type { WorkspaceView } from './WorkspaceChrome'
import { RangeFilterBar, bucketOfGran, civilCN, defaultRange, type FilterDim, type Gran } from './RangeFilterBar'
import { UNRECORDED_MODEL_KEY, currentIntlLocale, fmtTokens, modelLabel, protocolLabel } from './display'
import { Dashboard } from './Dashboard'
import { SettingsView } from './SettingsView'
import { GenericCallsTable, UnknownSamplesTable } from './GenericUnknownTables'
import { FlowsView } from './FlowsView'
import { AnalyticsView, type AnalyticsJumpSeed } from './AnalyticsView'
import './App.css'

export default function App() {
  const { t } = useTranslation()
  const [calls, setCalls] = useState<CallRow[]>([])
  /** calls 镜像（SSE 回调里判断"重推更新 vs 新行"用，避开 setState updater 副作用） */
  const callsRef = useRef<CallRow[]>([])
  useEffect(() => { callsRef.current = calls }, [calls])
  const [summary, setSummary] = useState<ProviderSummary[]>([])
  const [rangeModels, setRangeModels] = useState<ModelSummary[]>([])
  const [allProviders, setAllProviders] = useState<ProviderSummary[]>([])
  const [rangeStats, setRangeStats] = useState<RangeStats | null>(null)
  const [cacheHit, setCacheHit] = useState<{ num: number; denom: number } | null>(null)
  const [statsLoadedAt, setStatsLoadedAt] = useState<number | null>(null)
  const [statsError, setStatsError] = useState(false)
  const [loading, setLoading] = useState(true)
  const [refreshing, setRefreshing] = useState(false)
  const [refreshKey, setRefreshKey] = useState(0)
  // #calls 与 #stats 共享同一套北京时间范围 + 维度 + 多选过滤器状态与顶部卡片
  const today = useMemo(() => civilCN(Date.now()), [])
  const [gran, setGran] = useState<Gran>('week')
  const [dim, setDim] = useState<FilterDim>('provider')
  const [anchor, setAnchor] = useState(today)
  const [range, setRange] = useState<[number, number]>(() => defaultRange('week', today))
  const [selectedProviders, setSelectedProviders] = useState<string[]>([])
  const [selectedModels, setSelectedModels] = useState<string[]>([])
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
  const [analyticsSeed, setAnalyticsSeed] = useState<AnalyticsJumpSeed | null>(() => hashAnalyticsSeed(window.location.hash))
  const [selectedCallIds, setSelectedCallIds] = useState<number[]>([])
  useEffect(() => {
    const onHash = () => {
      setView(viewFromHash())
      setDrill(hashDrill(window.location.hash))
      const seed = hashAnalyticsSeed(window.location.hash)
      if (seed) setAnalyticsSeed(seed)
    }
    window.addEventListener('hashchange', onHash)
    return () => window.removeEventListener('hashchange', onHash)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])
  const changeView = (v: WorkspaceView) => {
    setView(v)
    window.location.hash =
      v === 'analytics' ? '#analytics' : v === 'dash' ? '#stats' : v === 'settings' ? '#settings' : v === 'flows' ? '#flows' : '#calls'
  }
  const jumpSelectionToAnalytics = () => {
    if (selectedCallIds.length === 0) return
    const minId = Math.min(...selectedCallIds)
    const maxId = Math.max(...selectedCallIds)
    const pickedRows = calls.filter((r) => selectedCallIds.includes(r.id))
    const uniqProcs = [...new Set(pickedRows.map((r) => r.process_name).filter((p): p is string => Boolean(p)))]
    const processes = uniqProcs.length === 1 ? uniqProcs : undefined
    const seed: AnalyticsJumpSeed = { fromId: minId, toId: maxId, processes, nonce: Date.now() }
    setAnalyticsSeed(seed)
    setView('analytics')
    const qs = new URLSearchParams({ from_id: String(minId), to_id: String(maxId) })
    if (processes && processes[0]) qs.set('process', processes[0])
    window.location.hash = `#analytics?${qs}`
  }
  /** 统计页「查看调用」下钻：共享同一套顶部筛选器，直接切到「按模型 + 选中该模型」并跳到 #calls */
  const drillDown = (model: string) => {
    setDrill(null)
    setDim('model')
    setSelectedModels([model])
    setView('calls')
    window.location.hash = '#calls'
  }
  const clearDrill = () => {
    setDrill(null)
    window.location.hash = '#calls'
  }
  const switchGran = (g: Gran) => {
    setGran(g)
    setRange(defaultRange(g, anchor))
  }
  const gotoDay = (y: number, m: number, d: number) => {
    const a = { y, m, d }
    setAnchor(a)
    setRange(defaultRange(gran, a))
  }
  const [onlyLlm, setOnlyLlm] = useState(true)
  // 69 号：三档列表——LLM 调用（calls）/ 未识别 LLM（generic_calls）/ Unknown 采样（./samples）
  const [listMode, setListMode] = useState<'llm' | 'generic' | 'unknown'>('llm')
  const [query, setQuery] = useState('')
  // 服务端搜索（防抖 300ms）——客户端只能过滤已加载页，搜不到未加载的
  const [debouncedQ, setDebouncedQ] = useState('')
  useEffect(() => {
    const t = setTimeout(() => setDebouncedQ(query.trim()), 300)
    return () => clearTimeout(t)
  }, [query])
  const [detail, setDetail] = useState<CallDetail | null>(null)
  const [detailOpen, setDetailOpen] = useState(false)
  const [detailLoading, setDetailLoading] = useState(false)
  const [detailError, setDetailError] = useState('')
  const [callContent, setCallContent] = useState<CallContent | null>(null)
  const [respJson, setRespJson] = useState('')
  const detailRequest = useRef(0)

  const activeProviders = useMemo(
    () => (dim === 'provider' ? selectedProviders : []),
    [dim, selectedProviders],
  )
  const activeModels = useMemo(
    () => (dim === 'model' ? selectedModels : []),
    [dim, selectedModels],
  )
  const effectiveFrom = drill ? drill.from : range[0]
  const effectiveTo = drill ? drill.to : range[1]
  const rangeBoundsRef = useRef<[number, number]>([effectiveFrom, effectiveTo])
  useEffect(() => { rangeBoundsRef.current = [effectiveFrom, effectiveTo] }, [effectiveFrom, effectiveTo])

  useEffect(() => {
    fetchSummary().then(setAllProviders).catch(() => { /* 忽略瞬时失败 */ })
  }, [refreshKey])

  const [drillTotal, setDrillTotal] = useState(0)
  const [filterFallback, setFilterFallback] = useState(false)
  const refresh = useCallback(async () => {
    setRefreshing(true)
    try {
      const callFilter = {
        from_ms: effectiveFrom,
        to_ms: effectiveTo,
        ...(drill ? { model: drill.model } : { models: activeModels, providers: activeProviders }),
        ...(debouncedQ ? { q: debouncedQ } : {}),
      }
      const [c, s, ms, st] = await Promise.all([
        fetchCalls(80, callFilter),
        fetchSummary(effectiveFrom, effectiveTo),
        fetchModelSummary(effectiveFrom, effectiveTo).catch(() => null),
        fetchStats(bucketOfGran(gran), effectiveFrom, effectiveTo, dim).catch(() => null),
      ])
      const ignoredByServer = !drill && (
        (activeProviders.length > 0 && c.some((r) => !activeProviders.includes(r.provider))) ||
        (activeModels.length > 0 && c.some((r) => !activeModels.includes(r.model || UNRECORDED_MODEL_KEY)))
      )
      setFilterFallback(ignoredByServer)
      setCalls(c)
      setHasMore(c.length >= 80) // 满页即可能还有更早的
      setSummary(s)
      setRangeModels(ms?.rows ?? [])
      setRangeStats(st)
      setCacheHit(ms?.cache_hit ?? null)
      setStatsError(!ms || !st)
      if (ms && st) setStatsLoadedAt(Date.now())
      // 搜索 / 下钻 / 多选筛选时拉服务端匹配数
      if (!ignoredByServer && (drill || debouncedQ || activeModels.length > 0 || activeProviders.length > 0)) {
        void fetchCallsCount(callFilter).then(setDrillTotal).catch(() => setDrillTotal(c.length))
      }
      setError('')
    } catch {
      setError(t('calls.readError'))
      setStatsError(true)
    } finally {
      setLoading(false)
      setRefreshing(false)
    }
  }, [drill, debouncedQ, effectiveFrom, effectiveTo, gran, dim, activeModels, activeProviders, t])

  const manualRefresh = useCallback(() => {
    void refresh()
    setRefreshKey((key) => key + 1)
  }, [refresh])

  const refreshRef = useRef(refresh)
  useEffect(() => { refreshRef.current = refresh }, [refresh])
  const sseWasDown = useRef(false)

  const loadMore = useCallback(async (): Promise<boolean> => {
    if (loadingMore || calls.length === 0) return false
    setLoadingMore(true)
    let got = false
    try {
      const before = calls[calls.length - 1].id
      const older = await fetchCalls(PAGE_BATCH, {
        before,
        from_ms: effectiveFrom,
        to_ms: effectiveTo,
        ...(drill ? { model: drill.model } : { models: activeModels, providers: activeProviders }),
        ...(debouncedQ ? { q: debouncedQ } : {}),
      })
      setCalls((prev) => {
        const seen = new Set(prev.map((r) => r.id))
        return [...prev, ...older.filter((r) => !seen.has(r.id))]
      })
      setHasMore(older.length >= PAGE_BATCH)
      got = older.length > 0
    } catch { /* 网络闪断：保留现状，可重点 */ } finally { setLoadingMore(false) }
    return got
  }, [calls, loadingMore, drill, effectiveFrom, effectiveTo, activeModels, activeProviders, debouncedQ])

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

  useEffect(() => { setPage(1) }, [range, dim, selectedProviders, selectedModels, refreshKey])
  useEffect(() => { void refresh() }, [refresh])
  useEffect(() => {
    return subscribeCalls((call) => {
      // 67 号：补全推送（Pending→Complete 重推）按 id 归位，不 prepend 置顶
      // 2026-12-14 修复：同一 id 的重推是"更新"不是"新调用"——统计卡片不再重复累加
      const isUpdate = callsRef.current.some((row) => row.id === call.id)
      setCalls((prev) => [...prev.filter((row) => row.id !== call.id), call]
        .sort((a, b) => b.id - a.id)
        .slice(0, 200))
      if (isUpdate) return
      const [fromBound, toBound] = rangeBoundsRef.current
      if (call.provider === 'Unknown' || call.ts_ms < fromBound || call.ts_ms >= toBound) return
      const deltaDenom = call.provider === 'AnthropicMessages'
        ? call.input_tokens + call.cache_read + (call.cache_write ?? 0)
        : call.input_tokens
      setCacheHit((prev) => prev ? { num: prev.num + call.cache_read, denom: prev.denom + deltaDenom } : prev)
      setSummary((prev) => {
        const existing = prev.find((item) => item.provider === call.provider)
        if (!existing) return [...prev, {
          provider: call.provider, calls: 1, input_tokens: call.input_tokens,
          output_tokens: call.output_tokens, cache_read: call.cache_read,
          hit_denom: deltaDenom, avg_duration_ms: call.duration_ms,
        }]
        return prev.map((item) => item.provider !== call.provider ? item : {
          ...item, calls: item.calls + 1,
          input_tokens: item.input_tokens + call.input_tokens,
          output_tokens: item.output_tokens + call.output_tokens,
          cache_read: item.cache_read + call.cache_read,
          ...(item.hit_denom !== undefined ? { hit_denom: item.hit_denom + deltaDenom } : {}),
          avg_duration_ms: (item.avg_duration_ms * item.calls + call.duration_ms) / (item.calls + 1),
        })
      })
    }, (up) => {
      // 2026-12-14：仅在真实断线重连后补拉（首连已在上面 refresh 过，不重复拉、不冲掉统计页请求）
      setLive(up)
      if (!up) {
        sseWasDown.current = true
      } else if (sseWasDown.current) {
        sseWasDown.current = false
        void refreshRef.current()
        setRefreshKey((key) => key + 1)
      }
    })
  }, [])

  const openDetail = useCallback(async (id: number) => {
    const current = ++detailRequest.current
    setDetailOpen(true)
    setDetailLoading(true)
    setDetail(null)
    setDetailError('')
    setCallContent(null)
    setRespJson('')
    try {
      const data = await fetchDetail(id)
      const [content, response] = await Promise.all([
        fetchCallContent(id).catch(() => null),
        data.response_blob_ref ? fetchBlob(data.response_blob_ref).catch(() => t('calls.respReadError')) : '',
      ])
      if (current !== detailRequest.current) return
      setDetail(data)
      setCallContent(content)
      setRespJson(response)
    } catch {
      if (current === detailRequest.current) setDetailError(t('calls.detailReadError'))
    } finally {
      if (current === detailRequest.current) setDetailLoading(false)
    }
  }, [t])

  const activeSel = dim === 'provider' ? selectedProviders : selectedModels
  const activeSelSet = useMemo(() => new Set(activeSel), [activeSel])

  const cardData = useMemo(() => {
    const cleanSummary = summary.filter((s) => s.provider !== 'Unknown')
    if (activeSelSet.size === 0) {
      const totals = cleanSummary.reduce(
        (acc, item) => ({
          calls: acc.calls + item.calls, inTok: acc.inTok + item.input_tokens,
          outTok: acc.outTok + item.output_tokens, cache: acc.cache + item.cache_read,
        }), { calls: 0, inTok: 0, outTok: 0, cache: 0 },
      )
      return { totals, hit: cacheHit, hitNote: undefined as string | undefined }
    }
    if (dim === 'provider') {
      const picked = cleanSummary.filter((s) => activeSelSet.has(s.provider))
      const totals = picked.reduce(
        (acc, item) => ({
          calls: acc.calls + item.calls, inTok: acc.inTok + item.input_tokens,
          outTok: acc.outTok + item.output_tokens, cache: acc.cache + item.cache_read,
        }), { calls: 0, inTok: 0, outTok: 0, cache: 0 },
      )
      const hitNum = totals.cache
      const hitDenom = picked.reduce((acc, item) => (
        acc + (item.hit_denom !== undefined
          ? item.hit_denom
          : item.provider === 'AnthropicMessages'
            ? item.input_tokens + item.cache_read
            : item.input_tokens)
      ), 0)
      const hasDenom = picked.every((p) => p.hit_denom !== undefined)
      return {
        totals,
        hit: { num: hitNum, denom: hitDenom },
        hitNote: hitDenom > 0
          ? t('cards.cacheHitNote', {
              num: fmtTokens(hitNum),
              denom: fmtTokens(hitDenom),
              mode: hasDenom ? t('cards.modeRow') : t('cards.modeProtocolFallback'),
            })
          : t('common.noData'),
      }
    }
    const pickedModels = rangeModels.filter((m) => activeSelSet.has(m.model))
    const totals = pickedModels.reduce(
      (acc, m) => ({
        calls: acc.calls + m.calls, inTok: acc.inTok + m.input_tokens,
        outTok: acc.outTok + m.output_tokens, cache: acc.cache + m.cache_read,
      }), { calls: 0, inTok: 0, outTok: 0, cache: 0 },
    )
    const hit = pickedModels.reduce(
      (acc, m) => ({ num: acc.num + m.cache_read, denom: acc.denom + m.hit_denom }),
      { num: 0, denom: 0 },
    )
    return { totals, hit, hitNote: undefined as string | undefined }
  }, [summary, cacheHit, dim, activeSelSet, rangeModels, t])

  const totals = cardData.totals

  const visibleCalls = useMemo(() => {
    // 服务端已按时间/模型/协议筛选；此处同时做一层客户端兜底，兼容尚未重启的旧 serve
    return calls.filter((call) => {
      if (onlyLlm && call.provider === 'Unknown') return false
      if (call.ts_ms < effectiveFrom || call.ts_ms >= effectiveTo) return false
      if (activeSelSet.size > 0) {
        if (dim === 'provider' && !activeSelSet.has(call.provider)) return false
        if (dim === 'model') {
          const m = call.model || UNRECORDED_MODEL_KEY
          if (!activeSelSet.has(m)) return false
        }
      }
      return true
    })
  }, [calls, onlyLlm, effectiveFrom, effectiveTo, activeSelSet, dim])
  const filtered = query.trim() !== '' || activeSelSet.size > 0 || !onlyLlm || drill !== null

  // 全库协议/方言（含 Gemini Web 等低频方言）
  const providerOptions = useMemo(() => {
    const counts = new Map<string, number>()
    for (const p of allProviders) {
      if (p.provider && p.provider !== 'Unknown') counts.set(p.provider, p.calls)
    }
    for (const p of summary) {
      if (p.provider && p.provider !== 'Unknown' && !counts.has(p.provider)) counts.set(p.provider, p.calls)
    }
    for (const r of rangeStats?.rows ?? []) {
      if (dim === 'provider' && r.series !== '__none' && !counts.has(r.series)) counts.set(r.series, 0)
    }
    for (const m of rangeModels) {
      for (const p of m.providers.split(',')) {
        const clean = p.trim()
        if (clean && !counts.has(clean)) counts.set(clean, 0)
      }
    }
    for (const p of selectedProviders) if (!counts.has(p)) counts.set(p, 0)
    return [...counts.entries()]
      .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
      .map(([value]) => ({ value, label: protocolLabel(value) }))
  }, [allProviders, summary, rangeStats, dim, rangeModels, selectedProviders])

  const modelOptions = useMemo(() => {
    const counts = new Map<string, number>()
    for (const m of rangeModels) counts.set(m.model, m.calls)
    for (const m of selectedModels) if (!counts.has(m)) counts.set(m, 0)
    return [...counts.entries()]
      .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
      .map(([name]) => ({ value: name, label: modelLabel(name) }))
  }, [rangeModels, selectedModels])

  return (
    <div className="app">
      <Sidebar view={view} onChange={changeView} />
      <div className="workspace">
        <header className="workspace-topbar">
          <div className="breadcrumb"><span>{t('nav.workspace')}</span><span className="breadcrumb-divider">/</span><strong>{view === 'calls' ? t('nav.calls') : view === 'analytics' ? t('nav.analytics') : view === 'dash' ? t('nav.stats') : view === 'flows' ? t('nav.flows') : t('nav.settings')}</strong></div>
          <div className="topbar-status">
            <span className="local-only"><SafetyCertificateOutlined />{t('nav.localOnly')}</span>
            <ConnectionStatus live={live} />
            {(view === 'calls' || view === 'analytics' || view === 'dash') && (
              <Button
                className="refresh-button"
                type="text"
                size="small"
                shape="circle"
                icon={<ReloadOutlined />}
                loading={refreshing}
                aria-label={t('common.refreshData')}
                title={t('common.refreshData')}
                onClick={manualRefresh}
              />
            )}
          </div>
        </header>
        <main className="workspace-content">
          {error && <Alert className="service-alert" type="warning" showIcon title={error} />}
          {view === 'settings' ? <SettingsView /> : view === 'flows' ? <FlowsView /> : view === 'analytics' ? (
            <AnalyticsView
              gran={gran}
              onGranChange={switchGran}
              anchor={anchor}
              onGotoDay={gotoDay}
              range={range}
              refreshKey={refreshKey}
              jumpSeed={analyticsSeed}
              onOpenCall={(id) => void openDetail(id)}
            />
          ) : <div className="page-stack">
            <RangeFilterBar
              gran={gran}
              onGranChange={switchGran}
              dim={dim}
              onDimChange={setDim}
              anchor={anchor}
              onGotoDay={gotoDay}
              range={range}
              selectedProviders={selectedProviders}
              onProvidersChange={setSelectedProviders}
              providerOptions={providerOptions}
              selectedModels={selectedModels}
              onModelsChange={setSelectedModels}
              modelOptions={modelOptions}
            />
            <UsageCards
              calls={totals.calls}
              inputTokens={totals.inTok}
              outputTokens={totals.outTok}
              cacheRead={totals.cache}
              cacheHit={cardData.hit}
              cacheHitNote={cardData.hitNote}
            />
            {view === 'dash' ? (
              <Dashboard
                dim={dim}
                range={range}
                selectedProviders={selectedProviders}
                selectedModels={selectedModels}
                data={rangeStats}
                models={rangeModels}
                providers={summary}
                loading={loading}
                error={statsError}
                loadedAt={statsLoadedAt}
                onDrillDown={drillDown}
              />
            ) : (
            <section className="calls-panel" aria-label={t('calls.panelAria')}>
            <div className="panel-heading"><div className="panel-title"><AppstoreOutlined /><h2>{drill ? t('calls.modelFilterPrefix') : gran === 'day' ? t('calls.headingDayScope') : gran === 'week' ? t('calls.headingWeekScope') : gran === 'month' ? t('calls.headingMonthScope') : t('calls.headingYearScope')}</h2><span className="count-badge" title={filtered ? t('calls.matchCountTitle') : undefined}>{drill || debouncedQ ? drillTotal : totals.calls}</span></div>
              <span className="panel-hint">{t('calls.clickHint')}</span></div>
            {drill && (
              <Alert className="drill-banner" type="info" showIcon closable onClose={clearDrill}
                title={t('calls.drillBanner', { model: modelLabel(drill.model), from: new Date(drill.from).toLocaleDateString(currentIntlLocale()), to: new Date(drill.to).toLocaleDateString(currentIntlLocale()), total: drillTotal })} />
            )}
            <div className="list-toolbar">
              {listMode === 'llm' && (
                <Input className="call-search" aria-label={t('calls.searchAria')} prefix={<SearchOutlined />} placeholder={t('calls.searchPlaceholder')} allowClear value={query} onChange={(event) => setQuery(event.target.value)} />
              )}
              <div className="list-filters">
                <Segmented aria-label={t('calls.recordScopeAria')} value={listMode} onChange={(value) => {
                  setListMode(value as typeof listMode)
                  setOnlyLlm(value !== 'all' ? true : false)
                }}
                  options={[
                    { label: t('calls.tabLlm'), value: 'llm' },
                    { label: t('calls.tabGeneric'), value: 'generic' },
                    { label: t('calls.tabUnknown'), value: 'unknown' },
                  ]} />
              </div>
            </div>
            {listMode === 'generic' && <GenericCallsTable />}
            {listMode === 'unknown' && <UnknownSamplesTable />}
            {listMode === 'llm' && <>
            {filterFallback && (
              <Alert className="drill-banner" type="info" showIcon
                title={t('calls.fallbackBanner', { shown: visibleCalls.length, total: totals.calls })} />
            )}
            {selectedCallIds.length > 0 && (
              <div className="calls-selection-bar">
                <span className="mono">
                  {t('calls.selectedBanner', {
                    count: selectedCallIds.length,
                    min: Math.min(...selectedCallIds),
                    max: Math.max(...selectedCallIds),
                  })}
                </span>
                <div className="calls-selection-actions">
                  <Button size="small" type="primary" icon={<NodeIndexOutlined />} onClick={jumpSelectionToAnalytics}>
                    {t('calls.jumpToAnalytics')} ➔
                  </Button>
                  <Button size="small" onClick={() => setSelectedCallIds([])}>
                    {t('calls.clearSelection')}
                  </Button>
                </div>
              </div>
            )}
            <CallTable calls={pageSlice(visibleCalls, page)} allLoadedCalls={visibleCalls}
                selectedIds={selectedCallIds} onSelectIds={setSelectedCallIds}
                loading={loading} onOpen={(id) => void openDetail(id)}
                page={page} total={filterFallback ? visibleCalls.length : (drill || debouncedQ || activeModels.length > 0 || activeProviders.length > 0) ? drillTotal : totals.calls} onPageChange={changePageSync} />
            {!loading && visibleCalls.length === 0 && !error && listMode === 'llm' && !filterFallback && (
              <p className="capture-hint">{filtered ? t('calls.emptyFiltered') : t('calls.emptyIdle')}</p>
            )}
            </>}
            <div className="panel-footer"><span><span className={live ? 'footer-dot connected' : 'footer-dot'} />{live ? t('calls.liveAutoUpdate') : t('calls.liveWaiting')}</span>
              <span>{t('common.localTime')}</span></div>
          </section>
            )}
          </div>}
          <footer className="workspace-footer"><span>LLM Inspector</span><span><BarChartOutlined />{t('nav.footerTagline')}</span></footer>
        </main>
      </div>
      <CallDetailDrawer open={detailOpen} detail={detail} loading={detailLoading} error={detailError} content={callContent} response={respJson}
        onOpenCall={(id) => void openDetail(id)}
        onClose={() => { detailRequest.current++; setDetailOpen(false) }} />
    </div>
  )
}
