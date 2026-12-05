import { useEffect, useId, useMemo, useState } from 'react'
import { Alert, Segmented, Empty, Spin, DatePicker, Button } from 'antd'
import dayjs from 'dayjs'
import { providerInfo } from './display'
import { fetchStats } from './api'
import type { RangeStats } from './types'

/**
 * 统计 dashboard：时间桶 × provider 聚合（/api/stats）。
 * 与浅色工作台共用配色，按协议固定颜色；保留现有 SVG 图表。
 */

export interface StatsRow {
  bucket: string
  provider: string
  calls: number
  input_tokens: number
  output_tokens: number
  cache_read: number
}

/** 颜色跟随实体（固定槽位，多出的折进 Other） */
const SLOT = ['#1d45a8', '#0398d5', '#277a60', '#b96b3c', '#7563ae']
const PROVIDER_SLOT: Record<string, number> = {
  AnthropicMessages: 0,
  OpenAiChatCompletions: 1,
  OpenAiResponses: 2,
  LlmGeneric: 3,
}

function fmtTok(n: number): string {
  if (n >= 1_000_000) return (n / 1_000_000).toFixed(1) + 'M'
  if (n >= 1_000) return (n / 1_000).toFixed(1) + 'k'
  return String(n)
}

interface Bucket {
  key: string
  label: string
  byProvider: Map<string, { calls: number; inTok: number; outTok: number }>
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
      // 44 号：当日逐小时只显 HH:00（bucket "YYYY-MM-DD HH:00"）；day 显 MM-DD
      const label = r.bucket.includes(' ')
        ? r.bucket.slice(11)
        : r.bucket.length > 10 ? r.bucket.slice(5) : r.bucket
      b = { key: r.bucket, label, byProvider: new Map(), calls: 0, inTok: 0, outTok: 0, cacheTok: 0 }
      map.set(r.bucket, b)
    }
    b.byProvider.set(r.provider, { calls: r.calls, inTok: r.input_tokens, outTok: r.output_tokens })
    b.calls += r.calls; b.inTok += r.input_tokens; b.outTok += r.output_tokens
    b.cacheTok += r.cache_read
  }
  return [...map.values()].sort((a, b) => a.key.localeCompare(b.key))
}

/** 44 号：北京时间 civil（UTC+8 无夏令时，纯整数运算）。 */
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
/** 北京时间当日 0 点（ms） */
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

function providerColor(p: string): string {
  return SLOT[PROVIDER_SLOT[p] ?? 4]
}

/** 堆叠柱（calls，按 provider 分色）；tokens 图复用同一渲染器换度量与系列。 */
function StackedBars({
  buckets, seriesOf, title, valueFmt,
}: {
  buckets: Bucket[]
  seriesOf: (b: Bucket) => Array<{ name: string; value: number; color: string }>
  title: string
  valueFmt: (n: number) => string
}) {
  const [hover, setHover] = useState<number | null>(null)
  const chartId = useId()
  const W = 560, H = 240, PAD_L = 52, PAD_B = 35, PAD_T = 16
  const plotW = W - PAD_L - 8, plotH = H - PAD_T - PAD_B
  const max = Math.max(1, ...buckets.map((b) => seriesOf(b).reduce((a, s) => a + s.value, 0)))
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
          <span key={name} className="dash-legend-item">
            <span className="dash-swatch" style={{ background: color }} />{name}
          </span>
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
          const segs = seriesOf(b).filter((s) => s.value > 0)
          const stackHeight = segs.reduce((sum, segment) => sum + segment.value, 0) / max * plotH
          const clipId = `${chartId}-bar-${i}`
          return (
            <g key={b.key} onMouseEnter={() => setHover(i)} onMouseLeave={() => setHover(null)}>
              <rect x={x - 4} y={PAD_T} width={bw + 8} height={plotH} fill={hover === i ? 'rgba(29,69,168,0.05)' : 'transparent'} />
              <defs>
                <clipPath id={clipId}>
                  <rect x={x} y={PAD_T + plotH - stackHeight} width={bw} height={stackHeight}
                    rx={Math.min(4, bw / 2, stackHeight / 2)} />
                </clipPath>
              </defs>
              {/* 圆角只属于整柱外轮廓；内部色块保持直角、无缝衔接。 */}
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

export function Dashboard({ refreshKey = 0 }: { refreshKey?: number }) {
  const [gran, setGran] = useState<Gran>('hour')
  const today = civilCN(Date.now())
  const [anchor, setAnchor] = useState(today) // 所选日（hour）/月由日推导/年
  const [range, setRange] = useState<[number, number]>(() => defaultRange('hour', today))
  const [data, setData] = useState<RangeStats | null>(null)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState(false)

  useEffect(() => {
    const controller = new AbortController()
    setLoading(true); setError(false)
    fetchStats(gran, range[0], range[1], controller.signal)
      .then(setData)
      .catch(() => { if (!controller.signal.aborted) { setError(true); setData(null) } })
      .finally(() => { if (!controller.signal.aborted) setLoading(false) })
    return () => controller.abort()
  }, [gran, range, refreshKey])

  const switchGran = (g: Gran) => {
    setGran(g)
    setRange(defaultRange(g, anchor)) // 切粒度按默认范围初始化（44 号 §二）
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

  return (
    <div className="dash">
      <div className="dash-bar">
        <div><h2>用量统计</h2><p>粒度与范围独立选择；四张卡片与图表使用同一范围</p></div>
        <Segmented value={gran} onChange={(v) => switchGran(v as Gran)}
          options={[
            { label: '小时', value: 'hour' }, { label: '天', value: 'day' },
            { label: '周', value: 'week' }, { label: '月', value: 'month' },
          ]} />
      </div>
      <div className="dash-controls">
        <DatePicker
          value={anchor ? dayjs(`${anchor.y}-${String(anchor.m).padStart(2, '0')}-${String(anchor.d).padStart(2, '0')}`) : null}
          onChange={(d) => { if (d) gotoDay(d.year(), d.month() + 1, d.date()) }}
          disabledDate={(cur) => cur.isAfter(dayjs(), 'day')}
        />
        <Button size="small" onClick={() => gotoDay(today.y, today.m, today.d)}>今天</Button>
        <span className="dash-range mono">
          范围：{fmtRange(range[0])} 至 {fmtRange(range[1])} · 北京时间（{gran === 'hour' ? '当日逐小时' : gran === 'day' ? '当月逐日' : gran === 'week' ? '当年逐周' : '当年逐月'}）
        </span>
      </div>
      <div className="dash-cards">
        {(() => {
          const inTok = t?.input_tokens ?? 0, cache = t?.cache_read ?? 0
          const hit = inTok + cache > 0 ? (cache / (inTok + cache)) * 100 : 0
          const cards: Array<[string, string, string?]> = [
            ['LLM 调用', fmtTok(t?.calls ?? 0)],
            ['输入用量', fmtTok(inTok + cache), '含缓存读取与非缓存输入'],
            ['输出用量', fmtTok(t?.output_tokens ?? 0)],
            ['缓存命中', `${hit.toFixed(1)}%`, `缓存读取 ${fmtTok(cache)} / 输入总量 ${fmtTok(inTok + cache)}`],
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
          <StackedBars buckets={buckets} title="调用次数" valueFmt={(n) => String(Math.round(n))}
            seriesOf={(b) => [...b.byProvider.entries()].map(([p, v]) => ({
              name: providerInfo(p).protocol, value: v.calls, color: providerColor(p) }))} />
          <StackedBars buckets={buckets} title="Tokens（输入 / 输出 / 缓存读取）" valueFmt={fmtTok}
            seriesOf={(b) => [
              { name: '输入', value: b.inTok, color: '#1d45a8' },
              { name: '输出', value: b.outTok, color: '#0398d5' },
              { name: '缓存读取', value: b.cacheTok, color: '#277a60' },
            ]} />
        </div>
      )}
    </div>
  )
}
