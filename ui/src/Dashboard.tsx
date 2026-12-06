import { useEffect, useMemo, useState } from 'react'
import { Alert, Segmented, Empty, Spin, DatePicker, Button, Table, Tag } from 'antd'
import type { ColumnsType } from 'antd/es/table'
import { DownloadOutlined, EyeOutlined } from '@ant-design/icons'
import dayjs from 'dayjs'
import { providerInfo, fmtTokens } from './display'
import { fetchStats, fetchModelSummary } from './api'
import type { RangeStats, ModelSummary } from './types'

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
        : r.bucket.length > 10 ? r.bucket.slice(5) : r.bucket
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

/** 北京时间 civil（UTC+8 无夏令时，纯整数运算）。 */
function civilCN(ms: number): { y: number; m: number; d: number } {
  const local = ms + 8 * 3600 * 1000
  const days = Math.floor(local / 86_400_000)
  const z = days + 719_468
  const era = Math.floor(z / 146_097)
  const doe = z - era * 146_097
  const yoe = Math.floor((doe - Math.floor(doe / 1460) + Math.floor(doe / 36_524) - Math.floor(doe / 146_096)) / 365)
  const y0 = yoe + era * 400
  const doy = doe - (365 * yoe + Math.floor(yoe / 4) - Math.floor(yoe / 100))
  const mp = Math.floor((5 * doy + 2) / 153)
  const d = doy - Math.floor((153 * mp + 2) / 5) + 1
  const m = mp < 10 ? mp + 3 : mp - 9
  return { y: m <= 2 ? y0 + 1 : y0, m, d }
}
function daysFromCivil(y: number, m: number, d: number): number {
  const yy = m <= 2 ? y - 1 : y
  const era = Math.floor(yy / 400)
  const yoe = yy - era * 400
  const mp = m > 2 ? m - 3 : m + 9
  const doy = Math.floor((153 * mp + 2) / 5) + d - 1
  return era * 146_097 + yoe * 365 + Math.floor(yoe / 4) - Math.floor(yoe / 100) + doy - 719_468
}
const dayStartCN = (y: number, m: number, d: number) => daysFromCivil(y, m, d) * 86_400_000 - 8 * 3600 * 1000

type Gran = 'hour' | 'day' | 'week' | 'month'
/** 44 号 §二：粒度决定范围控件（hour=选某天、day=选某月、week/month=选某年） */
function defaultRange(g: Gran, anchorDay: { y: number; m: number; d: number }): [number, number] {
  if (g === 'hour') {
    const s = dayStartCN(anchorDay.y, anchorDay.m, anchorDay.d)
    return [s, s + 86_400_000]
  }
  if (g === 'day') {
    const [ny, nm] = anchorDay.m === 12 ? [anchorDay.y + 1, 1] : [anchorDay.y, anchorDay.m + 1]
    return [dayStartCN(anchorDay.y, anchorDay.m, 1), dayStartCN(ny, nm, 1)]
  }
  return [dayStartCN(anchorDay.y, 1, 1), dayStartCN(anchorDay.y + 1, 1, 1)]
}

/** 堆叠柱（序列 = 协议或模型；>8 系列时 Top8+其他，不静默漏算） */
function StackedBars({
  buckets, seriesOf, title, valueFmt, hidden, onToggle,
}: {
  buckets: Bucket[]
  seriesOf: (b: Bucket) => Array<{ name: string; value: number; color: string }>
  title: string
  valueFmt: (n: number) => string
  hidden: Set<string>
  onToggle: (name: string) => void
}) {
  const [hover, setHover] = useState<number | null>(null)
  const W = 560, H = 240, PAD_L = 52, PAD_B = 35, PAD_T = 16
  const plotW = W - PAD_L - 8, plotH = H - PAD_T - PAD_B
  const visible = (b: Bucket) => seriesOf(b).filter((s) => !hidden.has(s.name) && s.value > 0)
  const max = Math.max(1, ...buckets.map((b) => visible(b).reduce((a, s) => a + s.value, 0)))
  const bw = Math.min(26, (plotW / Math.max(1, buckets.length)) - 4)
  const ticks = [0, max / 2, max]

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
            onClick={() => onToggle(name)} title="点击显隐该系列">
            <span className="dash-swatch" style={{ background: color }} />{name}
          </button>
        ))}
      </div>
      <svg viewBox={`0 0 ${W} ${H}`} role="img" aria-label={title}>
        {ticks.map((t, i) => {
          const y = PAD_T + plotH - (t / max) * plotH
          return (
            <g key={i}>
              <line x1={PAD_L} x2={W - 8} y1={y} y2={y} stroke="#e7ecf4" strokeWidth={1} />
              <text x={PAD_L - 8} y={y + 4} textAnchor="end" fontSize={14} fill="#53627b" fontFamily="SF Mono, Menlo, monospace">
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
              {buckets.length <= 16 && (
                <text x={x + bw / 2} y={H - 8} textAnchor="middle" fontSize={13} fill="#53627b">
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
              {s.name} <b>{valueFmt(s.value)}</b>
            </div>
          ))}
        </div>
      )}
    </div>
  )
}

export function Dashboard({ refreshKey = 0, onDrillDown }: { refreshKey?: number; onDrillDown: (model: string, from: number, to: number) => void }) {
  const [gran, setGran] = useState<Gran>('hour')
  const [dim, setDim] = useState<'provider' | 'model'>('provider')
  const today = civilCN(Date.now())
  const [anchor, setAnchor] = useState(today)
  const [range, setRange] = useState<[number, number]>(() => defaultRange('hour', today))
  const [data, setData] = useState<RangeStats | null>(null)
  const [models, setModels] = useState<ModelSummary[]>([])
  const [hit, setHit] = useState<{ num: number; denom: number } | null>(null)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState(false)
  const [loadedAt, setLoadedAt] = useState<number | null>(null)
  const [hiddenSeries, setHiddenSeries] = useState<Set<string>>(new Set())

  useEffect(() => {
    const controller = new AbortController()
    setLoading(true); setError(false)
    Promise.all([
      fetchStats(gran, range[0], range[1], dim, controller.signal),
      fetchModelSummary(range[0], range[1], controller.signal),
    ])
      .then(([stats, ms]) => {
        setData(stats)
        setModels(ms.rows)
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

  const switchGran = (g: Gran) => {
    setGran(g)
    setRange(defaultRange(g, anchor))
  }
  const gotoDay = (y: number, m: number, d: number) => {
    const a = { y, m, d }
    setAnchor(a); setRange(defaultRange(gran, a))
  }
  const fmtRange = (ms: number) => {
    const c = civilCN(ms)
    return `${c.y}-${String(c.m).padStart(2, '0')}-${String(c.d).padStart(2, '0')}`
  }

  const buckets = useMemo(() => toBuckets(data?.rows ?? []), [data])
  const t = data?.totals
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
    return restSum > 0 ? [...main, { name: '其他', value: restSum, color: '#8b95a7' }] : main
  }

  const seriesForCalls = (b: Bucket) => foldOther(
    [...b.bySeries.entries()].map(([name, v]) => ({ name, value: v.calls, color: seriesColor(name, dim === 'provider') })))

  const downloadCsv = () => {
    const head = ['模型', '协议', '调用次数', '输入tokens', '输出tokens', '缓存读取', '平均耗时ms']
    const lines = [head.join(','), ...models.map((m) => [
      JSON.stringify(m.model), m.providers, m.calls, m.input_tokens, m.output_tokens, m.cache_read, m.avg_duration_ms,
    ].join(','))]
    const blob = new Blob(['﻿' + lines.join('\n')], { type: 'text/csv;charset=utf-8' })
    const url = URL.createObjectURL(blob)
    const a = document.createElement('a')
    a.href = url
    a.download = `model-usage_${fmtRange(range[0])}_${fmtRange(range[1] - 1)}.csv`
    a.click()
    URL.revokeObjectURL(url)
  }

  const modelColumns: ColumnsType<ModelSummary> = [
    { title: '模型', dataIndex: 'model', width: 200, render: (v: string) => v === '未记录模型' ? <Tag>未记录模型</Tag> : <span className="mono">{v}</span> },
    { title: '协议', dataIndex: 'providers', width: 150, render: (v: string) => v.split(',').map((p) => providerInfo(p).name).join('、') },
    { title: '调用次数', dataIndex: 'calls', width: 100, sorter: (a, b) => a.calls - b.calls, align: 'right', render: (v: number) => v.toLocaleString() },
    { title: '输入', dataIndex: 'input_tokens', width: 110, sorter: (a, b) => a.input_tokens - b.input_tokens, align: 'right', render: fmtTok },
    { title: '输出', dataIndex: 'output_tokens', width: 110, sorter: (a, b) => a.output_tokens - b.output_tokens, align: 'right', render: fmtTok },
    { title: '缓存读取', dataIndex: 'cache_read', width: 110, sorter: (a, b) => a.cache_read - b.cache_read, align: 'right', render: fmtTok },
    { title: '平均耗时', dataIndex: 'avg_duration_ms', width: 100, sorter: (a, b) => a.avg_duration_ms - b.avg_duration_ms, align: 'right', render: (v: number) => v ? `${(v / 1000).toFixed(1)}s` : '—' },
    {
      title: '', key: 'act', width: 110,
      render: (_, m) => <Button size="small" icon={<EyeOutlined />}
        onClick={() => onDrillDown(m.model, range[0], range[1])}>查看调用</Button>,
    },
  ]

  return (
    <div className="dash">
      <div className="dash-controls">
        <h2 className="dash-title">用量统计</h2>
        <Segmented value={gran} onChange={(v) => switchGran(v as Gran)}
          options={[
            { label: '小时', value: 'hour' }, { label: '天', value: 'day' },
            { label: '周', value: 'week' }, { label: '月', value: 'month' },
          ]} />
        <Segmented value={dim} onChange={(v) => setDim(v as typeof dim)}
          options={[{ label: '按模型', value: 'model' }, { label: '按协议', value: 'provider' }]} />
        <DatePicker size="small"
          value={anchor ? dayjs(`${anchor.y}-${String(anchor.m).padStart(2, '0')}-${String(anchor.d).padStart(2, '0')}`) : null}
          onChange={(d) => { if (d) gotoDay(d.year(), d.month() + 1, d.date()) }}
          disabledDate={(cur) => cur.isAfter(dayjs(), 'day')} />
        <Button size="small" onClick={() => gotoDay(today.y, today.m, today.d)}>今天</Button>
        <span className="dash-range mono">
          {fmtRange(range[0])} ~ {fmtRange(range[1])}（北京时间的{gran === 'hour' ? '当日' : gran === 'day' ? '当月' : '当年'}）
        </span>
      </div>
      <div className="dash-cards">
        {(() => {
          const inTok = t?.input_tokens ?? 0, cache = t?.cache_read ?? 0
          // 47 号 §四：命中率用逐行分母口径（cache_hit_range）；无数据时显示 —
          const hitPct = hit && hit.denom > 0 ? (hit.num / hit.denom) * 100 : null
          const cards: Array<[string, string, string?]> = [
            ['LLM 调用', fmtTok(t?.calls ?? 0)],
            ['输入用量', fmtTok(inTok + cache), '含缓存读取与非缓存输入'],
            ['输出用量', fmtTok(t?.output_tokens ?? 0)],
            ['缓存命中', hitPct === null ? '—' : `${hitPct.toFixed(1)}%`,
              hit && hit.denom > 0 ? `缓存读取 ${fmtTok(hit.num)} / 输入分母 ${fmtTok(hit.denom)}（逐行口径）` : '该范围无用量数据'],
          ]
          return cards.map(([label, v, note]) => (
            <div key={label} className="dash-card"><span>{label}</span><strong className="mono">{v}</strong>{note ? <em className="dash-card-note">{note}</em> : null}</div>
          ))
        })()}
      </div>
      {loading ? <div className="dash-empty center"><Spin /></div>
        : error ? <Alert type="warning" showIcon title="统计数据读取失败，请刷新重试。" />
        : empty ? <div className="dash-empty"><Empty description="所选范围暂无统计记录" /></div> : (
        <div className="dash-grid">
          <StackedBars buckets={buckets} title={`调用次数（按${dim === 'model' ? '模型' : '协议'}）`}
            valueFmt={(n) => String(Math.round(n))} seriesOf={seriesForCalls}
            hidden={hiddenSeries} onToggle={toggleSeries} />
          <StackedBars buckets={buckets} title="Tokens（输入 / 输出 / 缓存读取）" valueFmt={fmtTok}
            seriesOf={(b) => [
              { name: '输入', value: b.inTok, color: '#1d45a8' },
              { name: '输出', value: b.outTok, color: '#0398d5' },
              { name: '缓存读取', value: b.cacheTok, color: '#277a60' },
            ]}
            hidden={hiddenSeries} onToggle={toggleSeries} />
        </div>
      )}
      {!loading && !error && (
        <section className="dash-models">
          <div className="panel-heading">
            <div className="panel-title"><h3>模型汇总</h3>
              {loadedAt && <span className="cc-meta">最近加载 {new Date(loadedAt).toLocaleTimeString('zh-CN', { hour12: false })}</span>}
            </div>
            <Button size="small" icon={<DownloadOutlined />} onClick={downloadCsv}
              disabled={models.length === 0}>下载 CSV</Button>
          </div>
          <Table<ModelSummary> rowKey="model" size="small" columns={modelColumns} dataSource={models}
            pagination={false} scroll={{ y: 320 }}
            summary={() => {
              const sum = models.reduce((a, m) => ({
                calls: a.calls + m.calls, i: a.i + m.input_tokens, o: a.o + m.output_tokens, c: a.c + m.cache_read,
              }), { calls: 0, i: 0, o: 0, c: 0 })
              if (models.length === 0) return null
              return <Table.Summary fixed>
                <Table.Summary.Row>
                  <Table.Summary.Cell index={0}><strong>合计（与上方卡片一致）</strong></Table.Summary.Cell>
                  <Table.Summary.Cell index={1} />
                  <Table.Summary.Cell index={2} align="right"><strong>{sum.calls.toLocaleString()}</strong></Table.Summary.Cell>
                  <Table.Summary.Cell index={3} align="right"><strong>{fmtTok(sum.i)}</strong></Table.Summary.Cell>
                  <Table.Summary.Cell index={4} align="right"><strong>{fmtTok(sum.o)}</strong></Table.Summary.Cell>
                  <Table.Summary.Cell index={5} align="right"><strong>{fmtTok(sum.c)}</strong></Table.Summary.Cell>
                  <Table.Summary.Cell index={6} /><Table.Summary.Cell index={7} />
                </Table.Summary.Row>
              </Table.Summary>
            }} />
        </section>
      )}
    </div>
  )
}
