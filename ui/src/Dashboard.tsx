import { useEffect, useMemo, useState } from 'react'
import { Alert, Empty, Spin, Button, Table, Tag } from 'antd'
import type { ColumnsType } from 'antd/es/table'
import { DownloadOutlined, EyeOutlined } from '@ant-design/icons'
import { useTranslation } from 'react-i18next'
import i18n from './i18n'
import { UNRECORDED_MODEL_KEY, currentIntlLocale, fmtTokens, modelLabel, protocolLabel } from './display'
import { UsageCards } from './WorkspaceChrome'
import { RangeFilterBar, civilCN, defaultRange, fmtRangeDay, type FilterDim, type Gran } from './RangeFilterBar'
import { fetchStats, fetchModelSummary, fetchSummary } from './api'
import type { RangeStats, ModelSummary, ProviderSummary } from './types'

/**
 * 统计 dashboard（44 号范围口径 + 47 号 B 模型拆分）。
 * 序列维度可切 模型/协议；模型汇总表与卡片同一范围、同一口径；
 * 「查看调用」下钻到 #calls 带服务端筛选（不做客户端假筛选）。
 */

export interface StatsRow {
  bucket: string
  series: string
  calls: number
  input_tokens: number
  output_tokens: number
  cache_read: number
}

/** 颜色跟随实体（固定槽位 + 名称稳定散列，跨刷新一致；多出的折入「其他」） */
const SLOT = ['#1d45a8', '#0398d5', '#277a60', '#b96b3c', '#7563ae', '#a83a5e', '#3a6fb0', '#8a7f3c']
const PROVIDER_SLOT: Record<string, number> = {
  AnthropicMessages: 0,
  OpenAiChatCompletions: 1,
  OpenAiResponses: 2,
  LlmGeneric: 3,
  Gemini: 4,
}
function seriesColor(name: string, isProvider: boolean): string {
  if (isProvider && name in PROVIDER_SLOT) return SLOT[PROVIDER_SLOT[name]]
  let h = 0
  for (let i = 0; i < name.length; i++) h = (h * 31 + name.charCodeAt(i)) >>> 0
  return SLOT[h % SLOT.length]
}

const fmtTok = fmtTokens

interface Bucket {
  key: string
  label: string
  bySeries: Map<string, { calls: number; inTok: number; outTok: number }>
  calls: number
  inTok: number
  outTok: number
  cacheTok: number
}

function toBuckets(rows: StatsRow[]): Bucket[] {
  const map = new Map<string, Bucket>()
  for (const r of rows) {
    let b = map.get(r.bucket)
    if (!b) {
      const label = r.bucket.includes(' ')
        ? r.bucket.slice(11)
        : /^\d{4}-\d{2}$/.test(r.bucket)
          ? i18n.t('stats.monthLabel', { m: Number(r.bucket.slice(5)) })
          : /^\d{4}-\d{2}-\d{2}$/.test(r.bucket)
            ? r.bucket.slice(5)
            : r.bucket
      b = { key: r.bucket, label, bySeries: new Map(), calls: 0, inTok: 0, outTok: 0, cacheTok: 0 }
      map.set(r.bucket, b)
    }
    if (r.series !== '__none') {
      b.bySeries.set(r.series, { calls: r.calls, inTok: r.input_tokens, outTok: r.output_tokens })
    }
    b.calls += r.calls; b.inTok += r.input_tokens; b.outTok += r.output_tokens
    b.cacheTok += r.cache_read
  }
  return [...map.values()].sort((a, b) => a.key.localeCompare(b.key))
}

/** 堆叠柱（序列 = 协议或模型；>8 系列时 Top8+其他，不静默漏算） */
function StackedBars({
  buckets, seriesOf, title, valueFmt, hidden, onToggle, labelOf = (n) => n,
}: {
  buckets: Bucket[]
  seriesOf: (b: Bucket) => Array<{ name: string; value: number; color: string }>
  title: string
  valueFmt: (n: number) => string
  hidden: Set<string>
  onToggle: (name: string) => void
  labelOf?: (name: string) => string
}) {
  const { t } = useTranslation()
  const [hover, setHover] = useState<number | null>(null)
  const W = 560, H = 240, PAD_L = 64, PAD_B = 34, PAD_T = 16
  const plotW = W - PAD_L - 10, plotH = H - PAD_T - PAD_B
  const visible = (b: Bucket) => seriesOf(b).filter((s) => !hidden.has(s.name) && s.value > 0)
  const max = Math.max(1, ...buckets.map((b) => visible(b).reduce((a, s) => a + s.value, 0)))
  const bw = Math.min(26, (plotW / Math.max(1, buckets.length)) - 4)
  const ticks = [0, max / 2, max]
  const labelStep = buckets.length <= 12 ? 1 : Math.ceil(buckets.length / 8)

  const legend = useMemo(() => {
    const names = new Map<string, string>()
    for (const b of buckets) for (const s of seriesOf(b)) if (s.value > 0) names.set(s.name, s.color)
    return [...names.entries()]
  }, [buckets, seriesOf])

  return (
    <div className="dash-chart">
      <div className="dash-chart-title">{title}</div>
      <div className="dash-legend">
        {legend.map(([name, color]) => (
          // 图例开关只控制图形可见性，不改范围卡片（47 号 B）
          <button key={name} className={`dash-legend-item ${hidden.has(name) ? 'muted' : ''}`}
            onClick={() => onToggle(name)} title={t('stats.toggleSeriesTip')}>
            <span className="dash-swatch" style={{ background: color }} />{labelOf(name)}
          </button>
        ))}
      </div>
      <svg viewBox={`0 0 ${W} ${H}`} role="img" aria-label={title}>
        {ticks.map((t, i) => {
          const y = PAD_T + plotH - (t / max) * plotH
          return (
            <g key={i}>
              <line x1={PAD_L} x2={W - 8} y1={y} y2={y} stroke="#e7ecf4" strokeWidth={1} />
              <text x={PAD_L - 8} y={y + 4} textAnchor="end" fontSize={12} fill="#53627b" fontFamily="SF Mono, Menlo, monospace">
                {valueFmt(t)}
              </text>
            </g>
          )
        })}
        {buckets.map((b, i) => {
          const x = PAD_L + (i + 0.5) * (plotW / Math.max(1, buckets.length)) - bw / 2
          let y = PAD_T + plotH
          const segs = visible(b)
          const stackHeight = segs.reduce((sum, s) => sum + s.value, 0) / max * plotH
          const clipId = `sb-${title.length}-${i}`
          return (
            <g key={b.key} onMouseEnter={() => setHover(i)} onMouseLeave={() => setHover(null)}>
              <rect x={x - 4} y={PAD_T} width={bw + 8} height={plotH} fill={hover === i ? 'rgba(29,69,168,0.05)' : 'transparent'} />
              <defs>
                <clipPath id={clipId}>
                  <rect x={x} y={PAD_T + plotH - stackHeight} width={bw} height={stackHeight}
                    rx={Math.min(4, bw / 2, stackHeight / 2)} />
                </clipPath>
              </defs>
              <g clipPath={`url(#${clipId})`}>
                {segs.map((s) => {
                  const h = (s.value / max) * plotH
                  y -= h
                  return <rect key={s.name} x={x} y={y} width={bw} height={h} fill={s.color} />
                })}
              </g>
              {i % labelStep === 0 && (
                <text x={x + bw / 2} y={H - 10} textAnchor="middle" fontSize={12} fill="#53627b">
                  {b.label}
                </text>
              )}
            </g>
          )
        })}
      </svg>
      {hover !== null && buckets[hover] && (
        <div className="dash-tip">
          <div className="dash-tip-title">{buckets[hover].key}</div>
          {seriesOf(buckets[hover]).filter((s) => s.value > 0).map((s) => (
            <div key={s.name} className="dash-tip-row">
              <span className="dash-swatch" style={{ background: s.color }} />
              {labelOf(s.name)} <b>{valueFmt(s.value)}</b>
            </div>
          ))}
        </div>
      )}
    </div>
  )
}

export function Dashboard({ refreshKey = 0, onDrillDown }: { refreshKey?: number; onDrillDown: (model: string, from: number, to: number) => void }) {
  const { t } = useTranslation()
  const [gran, setGran] = useState<Gran>('hour')
  const [dim, setDim] = useState<'provider' | 'model'>('provider')
  const today = civilCN(Date.now())
  const [anchor, setAnchor] = useState(today)
  const [range, setRange] = useState<[number, number]>(() => defaultRange('hour', today))
  const [data, setData] = useState<RangeStats | null>(null)
  const [models, setModels] = useState<ModelSummary[]>([])
  const [rangeProviders, setRangeProviders] = useState<ProviderSummary[]>([])
  const [hit, setHit] = useState<{ num: number; denom: number } | null>(null)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState(false)
  const [loadedAt, setLoadedAt] = useState<number | null>(null)
  const [hiddenSeries, setHiddenSeries] = useState<Set<string>>(new Set())
  const [selectedProviders, setSelectedProviders] = useState<string[]>([])
  const [selectedModels, setSelectedModels] = useState<string[]>([])
  const [allProviders, setAllProviders] = useState<ProviderSummary[]>([])

  // 全部协议/方言候选：拉全库 summary（仅几行，不新开接口），确保「Gemini Web（方言）」等低频方言也在下拉里
  useEffect(() => {
    fetchSummary().then(setAllProviders).catch(() => { /* 忽略瞬时失败，回落到当前范围 */ })
  }, [refreshKey])

  useEffect(() => {
    const controller = new AbortController()
    setLoading(true); setError(false)
    Promise.all([
      fetchStats(gran, range[0], range[1], dim, controller.signal),
      fetchModelSummary(range[0], range[1], controller.signal),
      fetchSummary(range[0], range[1], controller.signal),
    ])
      .then(([stats, ms, ps]) => {
        setData(stats)
        setModels(ms.rows)
        setRangeProviders(ps.filter((p) => p.provider && p.provider !== 'Unknown'))
        setHit(ms.cache_hit)
        setLoadedAt(Date.now())
      })
      .catch(() => { if (!controller.signal.aborted) { setError(true); setData(null); setLoadedAt(null) } })
      .finally(() => { if (!controller.signal.aborted) setLoading(false) })
    return () => controller.abort()
  }, [gran, range, dim, refreshKey])

  const toggleSeries = (name: string) => {
    setHiddenSeries((prev) => {
      const next = new Set(prev)
      if (next.has(name)) next.delete(name); else next.add(name)
      return next
    })
  }

  const switchDim = (next: FilterDim) => {
    setDim(next)
    setHiddenSeries(new Set())
  }
  const switchGran = (g: Gran) => {
    setGran(g)
    setRange(defaultRange(g, anchor))
  }
  const gotoDay = (y: number, m: number, d: number) => {
    const a = { y, m, d }
    setAnchor(a); setRange(defaultRange(gran, a))
  }
  const fmtRange = fmtRangeDay

  const rawRows = data?.rows ?? []
  const activeSelection = dim === 'provider' ? selectedProviders : selectedModels
  const selSet = useMemo(() => new Set(activeSelection), [activeSelection])

  // 下拉候选项：协议取全库 summary（含方言）+ 当前范围 + 已选项，按调用次数降序
  const providerOptions = useMemo(() => {
    const counts = new Map<string, number>()
    for (const p of allProviders) {
      if (p.provider && p.provider !== 'Unknown') counts.set(p.provider, p.calls)
    }
    for (const r of rawRows) {
      if (dim === 'provider' && r.series !== '__none' && !counts.has(r.series)) {
        counts.set(r.series, 0)
      }
    }
    for (const m of models) {
      for (const p of m.providers.split(',')) {
        const clean = p.trim()
        if (clean && !counts.has(clean)) counts.set(clean, 0)
      }
    }
    for (const p of selectedProviders) if (!counts.has(p)) counts.set(p, 0)
    return [...counts.entries()]
      .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
      .map(([p]) => ({ value: p, label: protocolLabel(p) }))
  }, [allProviders, rawRows, dim, models, selectedProviders])

  const modelOptions = useMemo(() => {
    const counts = new Map<string, number>()
    for (const m of models) counts.set(m.model, m.calls)
    for (const m of selectedModels) if (!counts.has(m)) counts.set(m, 0)
    return [...counts.entries()]
      .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
      .map(([name]) => ({ value: name, label: modelLabel(name) }))
  }, [models, selectedModels])

  const filteredRows = useMemo(() => {
    if (selSet.size === 0) return rawRows
    return rawRows.filter((r) => r.series !== '__none' && selSet.has(r.series))
  }, [rawRows, selSet])

  const buckets = useMemo(() => toBuckets(filteredRows), [filteredRows])

  const filteredTotals = useMemo(() => {
    if (selSet.size === 0) return data?.totals ?? null
    return filteredRows.reduce((acc, r) => ({
      calls: acc.calls + r.calls,
      input_tokens: acc.input_tokens + r.input_tokens,
      output_tokens: acc.output_tokens + r.output_tokens,
      cache_read: acc.cache_read + r.cache_read,
    }), { calls: 0, input_tokens: 0, output_tokens: 0, cache_read: 0 })
  }, [data, filteredRows, selSet])

  const filteredModels = useMemo(() => {
    if (selSet.size === 0) return models
    if (dim === 'model') return models.filter((m) => selSet.has(m.model))
    return models.filter((m) =>
      m.providers.split(',').some((p) => selSet.has(p.trim())))
  }, [models, dim, selSet])

  const filteredProviders = useMemo(() => {
    const base = [...rangeProviders].sort((a, b) => b.calls - a.calls)
    if (dim !== 'provider' || selSet.size === 0) return base
    return base.filter((p) => selSet.has(p.provider))
  }, [rangeProviders, dim, selSet])

  const hasMixedProviderModel = useMemo(() => {
    if (dim !== 'provider' || selSet.size === 0) return false
    return filteredModels.some((m) =>
      m.providers.split(',').some((p) => {
        const clean = p.trim()
        return clean && !selSet.has(clean)
      }))
  }, [dim, selSet, filteredModels])

  const providerDenomOf = (p: ProviderSummary) =>
    p.hit_denom !== undefined
      ? p.hit_denom
      : p.provider === 'AnthropicMessages'
        ? p.input_tokens + p.cache_read
        : p.input_tokens

  const filteredHit = useMemo(() => {
    if (selSet.size === 0) return hit
    if (dim === 'provider') {
      return filteredProviders.reduce(
        (acc, p) => ({ num: acc.num + p.cache_read, denom: acc.denom + providerDenomOf(p) }),
        { num: 0, denom: 0 },
      )
    }
    return filteredModels.reduce(
      (acc, m) => ({ num: acc.num + m.cache_read, denom: acc.denom + m.hit_denom }),
      { num: 0, denom: 0 },
    )
  }, [selSet, hit, dim, filteredProviders, filteredModels])

  const totals = filteredTotals
  const empty = !loading && !error && buckets.length === 0

  // 模型维度的系列可能很多：Top8+其他（合计不漏）
  const modelTotals = useMemo(() => {
    const m = new Map<string, number>()
    for (const b of buckets) for (const [name, v] of b.bySeries) m.set(name, (m.get(name) ?? 0) + v.calls)
    return [...m.entries()].sort((a, b) => b[1] - a[1])
  }, [buckets])
  const topModels = useMemo(() => new Set(modelTotals.slice(0, 8).map(([n]) => n)), [modelTotals])
  const foldOther = (list: Array<{ name: string; value: number; color: string }>) => {
    if (dim !== 'model') return list
    const main = list.filter((s) => topModels.has(s.name))
    const rest = list.filter((s) => !topModels.has(s.name))
    const restSum = rest.reduce((a, s) => a + s.value, 0)
    return restSum > 0 ? [...main, { name: t('common.other'), value: restSum, color: '#8b95a7' }] : main
  }

  const seriesForCalls = (b: Bucket) => foldOther(
    [...b.bySeries.entries()].map(([name, v]) => ({ name, value: v.calls, color: seriesColor(name, dim === 'provider') })))

  const providerHitPctOf = (p: ProviderSummary) => {
    const denom = providerDenomOf(p)
    return denom > 0 ? (p.cache_read / denom) * 100 : null
  }

  const downloadCsv = () => {
    const lines = dim === 'provider'
      ? [
          [t('stats.colProtocol'), t('stats.colRawId'), t('stats.colCalls'), t('stats.colInputCsv'), t('stats.colOutputCsv'), t('stats.colHitCsv'), t('stats.colDurationCsv')].join(','),
          ...filteredProviders.map((p) => {
            const pct = providerHitPctOf(p)
            return [
              JSON.stringify(protocolLabel(p.provider)),
              p.provider,
              p.calls,
              providerDenomOf(p),
              p.output_tokens,
              pct !== null ? pct.toFixed(1) : '',
              p.avg_duration_ms,
            ].join(',')
          }),
        ]
      : [
          [t('stats.colModel'), t('stats.colProtocol'), t('stats.colCalls'), t('stats.colInputCsv'), t('stats.colOutputCsv'), t('stats.colHitCsv'), t('stats.colDurationCsv')].join(','),
          ...filteredModels.map((m) => [
            JSON.stringify(m.model), m.providers, m.calls, m.hit_denom, m.output_tokens,
            m.hit_denom > 0 ? ((m.cache_read / m.hit_denom) * 100).toFixed(1) : '',
            m.avg_duration_ms,
          ].join(',')),
        ]
    const blob = new Blob(['\uFEFF' + lines.join('\n')], { type: 'text/csv;charset=utf-8' })
    const url = URL.createObjectURL(blob)
    const a = document.createElement('a')
    a.href = url
    const prefix = dim === 'provider' ? 'provider-usage' : 'model-usage'
    a.download = `${prefix}_${fmtRange(range[0])}_${fmtRange(range[1] - 1)}.csv`
    a.click()
    URL.revokeObjectURL(url)
  }

  // 与卡片同口径：输入用量 = 逐行口径 hit_denom（避免 OpenAI/Gemini 重复计入 cache_read）
  const hitPctOf = (m: ModelSummary) =>
    m.hit_denom > 0 ? (m.cache_read / m.hit_denom) * 100 : null

  const modelColumns: ColumnsType<ModelSummary> = [
    { title: t('stats.colModel'), dataIndex: 'model', width: 200, render: (v: string) => v === UNRECORDED_MODEL_KEY ? <Tag>{t('common.unrecordedModel')}</Tag> : <span className="mono">{v}</span> },
    { title: t('stats.colProtocol'), dataIndex: 'providers', width: 190, render: (v: string) => v.split(',').map((p) => protocolLabel(p.trim())).join(t('stats.listSep')) },
    { title: t('stats.colCalls'), dataIndex: 'calls', width: 100, sorter: (a, b) => a.calls - b.calls, align: 'right', render: (v: number) => v.toLocaleString() },
    {
      title: t('stats.colInput'), key: 'input', width: 110, align: 'right',
      sorter: (a, b) => a.hit_denom - b.hit_denom,
      onCell: () => ({ title: t('cards.inputUsageNote') }),
      render: (_, m) => fmtTok(m.hit_denom),
    },
    { title: t('stats.colOutput'), dataIndex: 'output_tokens', width: 110, sorter: (a, b) => a.output_tokens - b.output_tokens, align: 'right', render: fmtTok },
    {
      title: t('stats.colHit'), key: 'hit', width: 100, align: 'right',
      sorter: (a, b) => (hitPctOf(a) ?? -1) - (hitPctOf(b) ?? -1),
      onCell: (m) => ({ title: t('cards.cacheHitNote', { num: fmtTok(m.cache_read), denom: fmtTok(m.hit_denom), mode: t('cards.modeRow') }) }),
      render: (_, m) => {
        const p = hitPctOf(m)
        return p === null ? '—' : <span className="mono">{p.toFixed(1)}%</span>
      },
    },
    { title: t('stats.colAvgDuration'), dataIndex: 'avg_duration_ms', width: 100, sorter: (a, b) => a.avg_duration_ms - b.avg_duration_ms, align: 'right', render: (v: number) => v ? `${(v / 1000).toFixed(1)}s` : '—' },
    {
      title: '', key: 'act', width: 110,
      render: (_, m) => <Button size="small" icon={<EyeOutlined />}
        onClick={() => onDrillDown(m.model, range[0], range[1])}>{t('stats.viewCalls')}</Button>,
    },
  ]

  const providerColumns: ColumnsType<ProviderSummary> = [
    {
      title: t('stats.colProtocol'), dataIndex: 'provider', width: 220,
      render: (v: string) => protocolLabel(v),
    },
    { title: t('stats.colCalls'), dataIndex: 'calls', width: 110, sorter: (a, b) => a.calls - b.calls, align: 'right', render: (v: number) => v.toLocaleString() },
    {
      title: t('stats.colInput'), key: 'input', width: 120, align: 'right',
      sorter: (a, b) => providerDenomOf(a) - providerDenomOf(b),
      onCell: (p) => ({ title: p.hit_denom !== undefined ? t('cards.inputUsageNote') : t('stats.protocolFallbackTip') }),
      render: (_, p) => fmtTok(providerDenomOf(p)),
    },
    { title: t('stats.colOutput'), dataIndex: 'output_tokens', width: 110, sorter: (a, b) => a.output_tokens - b.output_tokens, align: 'right', render: fmtTok },
    {
      title: t('stats.colHit'), key: 'hit', width: 100, align: 'right',
      sorter: (a, b) => (providerHitPctOf(a) ?? -1) - (providerHitPctOf(b) ?? -1),
      onCell: (p) => {
        const d = providerDenomOf(p)
        const mode = p.hit_denom !== undefined ? t('cards.modeRow') : t('stats.protocolFallbackTip')
        return { title: t('cards.cacheHitNote', { num: fmtTok(p.cache_read), denom: fmtTok(d), mode }) }
      },
      render: (_, p) => {
        const pct = providerHitPctOf(p)
        return pct === null ? '—' : <span className="mono">{pct.toFixed(1)}%</span>
      },
    },
    { title: t('stats.colAvgDuration'), dataIndex: 'avg_duration_ms', width: 110, sorter: (a, b) => a.avg_duration_ms - b.avg_duration_ms, align: 'right', render: (v: number) => v ? `${(v / 1000).toFixed(1)}s` : '—' },
  ]

  return (
    <div className="dash">
      <RangeFilterBar
        gran={gran}
        onGranChange={switchGran}
        dim={dim}
        onDimChange={switchDim}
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
        calls={totals?.calls ?? 0}
        inputTokens={totals?.input_tokens ?? 0}
        outputTokens={totals?.output_tokens ?? 0}
        cacheRead={totals?.cache_read ?? 0}
        cacheHit={filteredHit}
        cacheHitNote={
          filteredHit && filteredHit.denom > 0
            ? t('cards.cacheHitNote', {
                num: fmtTok(filteredHit.num),
                denom: fmtTok(filteredHit.denom),
                mode: selSet.size > 0 && dim === 'provider' && filteredProviders.some((p) => p.hit_denom === undefined) ? t('cards.modeProtocolFallback') : t('cards.modeRow'),
              })
            : t('common.noData')
        }
      />
      {loading ? <div className="dash-empty center"><Spin /></div>
        : error ? <Alert type="warning" showIcon title={t('stats.readError')} />
        : empty ? <div className="dash-empty"><Empty description={t('stats.empty')} /></div> : (
        <div className="dash-grid">
          <StackedBars buckets={buckets} title={dim === 'model' ? t('stats.chartCallsByModel') : t('stats.chartCallsByProvider')}
            valueFmt={(n) => String(Math.round(n))} seriesOf={seriesForCalls}
            labelOf={dim === 'provider' ? protocolLabel : modelLabel}
            hidden={hiddenSeries} onToggle={toggleSeries} />
          <StackedBars buckets={buckets} title={t('stats.chartTokens')} valueFmt={fmtTok}
            seriesOf={(b) => [
              { name: t('stats.seriesInput'), value: b.inTok, color: '#1d45a8' },
              { name: t('stats.seriesOutput'), value: b.outTok, color: '#0398d5' },
              { name: t('stats.seriesCacheRead'), value: b.cacheTok, color: '#277a60' },
            ]}
            hidden={hiddenSeries} onToggle={toggleSeries} />
        </div>
      )}
      {!loading && !error && (
        <section className="dash-models">
          <div className="panel-heading">
            <div className="panel-title"><h3>{dim === 'provider' ? t('stats.summaryProvider') : t('stats.summaryModel')}</h3>
              {loadedAt && <span className="cc-meta">{t('stats.loadedAt', { time: new Date(loadedAt).toLocaleTimeString(currentIntlLocale(), { hour12: false }) })}</span>}
            </div>
            <Button size="small" icon={<DownloadOutlined />} onClick={downloadCsv}
              disabled={(dim === 'provider' ? filteredProviders.length : filteredModels.length) === 0}>{t('stats.downloadCsv')}</Button>
          </div>
          {dim === 'provider' ? (
            <Table<ProviderSummary> rowKey="provider" size="small" columns={providerColumns} dataSource={filteredProviders}
              pagination={false} scroll={{ y: 320 }}
              summary={() => {
                if (filteredProviders.length === 0) return null
                const sum = filteredProviders.reduce((a, p) => ({
                  calls: a.calls + p.calls,
                  inUse: a.inUse + providerDenomOf(p),
                  o: a.o + p.output_tokens,
                  num: a.num + p.cache_read,
                  denom: a.denom + providerDenomOf(p),
                  durSum: a.durSum + p.avg_duration_ms * p.calls,
                }), { calls: 0, inUse: 0, o: 0, num: 0, denom: 0, durSum: 0 })
                const avgDur = sum.calls > 0 ? sum.durSum / sum.calls : 0
                return <Table.Summary fixed>
                  <Table.Summary.Row>
                    <Table.Summary.Cell index={0}><strong>{t('stats.totalSameAsCards')}</strong></Table.Summary.Cell>
                    <Table.Summary.Cell index={1} align="right"><strong>{sum.calls.toLocaleString()}</strong></Table.Summary.Cell>
                    <Table.Summary.Cell index={2} align="right"><strong>{fmtTok(sum.inUse)}</strong></Table.Summary.Cell>
                    <Table.Summary.Cell index={3} align="right"><strong>{fmtTok(sum.o)}</strong></Table.Summary.Cell>
                    <Table.Summary.Cell index={4} align="right"><strong>{sum.denom > 0 ? `${(sum.num / sum.denom * 100).toFixed(1)}%` : '—'}</strong></Table.Summary.Cell>
                    <Table.Summary.Cell index={5} align="right"><strong>{avgDur ? `${(avgDur / 1000).toFixed(1)}s` : '—'}</strong></Table.Summary.Cell>
                  </Table.Summary.Row>
                </Table.Summary>
              }} />
          ) : (
            <Table<ModelSummary> rowKey="model" size="small" columns={modelColumns} dataSource={filteredModels}
              pagination={false} scroll={{ y: 320 }}
              summary={() => {
                const sum = filteredModels.reduce((a, m) => ({
                  calls: a.calls + m.calls,
                  inUse: a.inUse + m.hit_denom,
                  o: a.o + m.output_tokens,
                  num: a.num + m.cache_read,
                  denom: a.denom + m.hit_denom,
                }), { calls: 0, inUse: 0, o: 0, num: 0, denom: 0 })
                if (filteredModels.length === 0) return null
                return <Table.Summary fixed>
                  <Table.Summary.Row>
                    <Table.Summary.Cell index={0}>
                      <strong>{selSet.size > 0 && hasMixedProviderModel ? t('stats.totalMixedProviders') : t('stats.totalSameAsCards')}</strong>
                    </Table.Summary.Cell>
                    <Table.Summary.Cell index={1} />
                    <Table.Summary.Cell index={2} align="right"><strong>{sum.calls.toLocaleString()}</strong></Table.Summary.Cell>
                    <Table.Summary.Cell index={3} align="right"><strong>{fmtTok(sum.inUse)}</strong></Table.Summary.Cell>
                    <Table.Summary.Cell index={4} align="right"><strong>{fmtTok(sum.o)}</strong></Table.Summary.Cell>
                    <Table.Summary.Cell index={5} align="right"><strong>{sum.denom > 0 ? `${(sum.num / sum.denom * 100).toFixed(1)}%` : '—'}</strong></Table.Summary.Cell>
                    <Table.Summary.Cell index={6} /><Table.Summary.Cell index={7} />
                  </Table.Summary.Row>
                </Table.Summary>
              }} />
          )}
        </section>
      )}
    </div>
  )
}
