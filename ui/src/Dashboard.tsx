import { useEffect, useId, useMemo, useState } from 'react'
import { Alert, Segmented, Empty, Spin } from 'antd'
import { providerInfo } from './display'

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
}

function toBuckets(rows: StatsRow[]): Bucket[] {
  const map = new Map<string, Bucket>()
  for (const r of rows) {
    let b = map.get(r.bucket)
    if (!b) {
      const label = r.bucket.length > 10 ? r.bucket.slice(5) : r.bucket
      b = { key: r.bucket, label, byProvider: new Map(), calls: 0, inTok: 0, outTok: 0 }
      map.set(r.bucket, b)
    }
    b.byProvider.set(r.provider, { calls: r.calls, inTok: r.input_tokens, outTok: r.output_tokens })
    b.calls += r.calls; b.inTok += r.input_tokens; b.outTok += r.output_tokens
  }
  return [...map.values()]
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
  const [bucket, setBucket] = useState<'hour' | 'day' | 'week' | 'month'>('hour')
  const [rows, setRows] = useState<StatsRow[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState(false)

  useEffect(() => {
    const controller = new AbortController()
    setLoading(true)
    setError(false)
    fetch(`http://127.0.0.1:8642/api/stats?bucket=${bucket}`, { signal: controller.signal })
      .then((response) => { if (!response.ok) throw new Error('stats'); return response.json() })
      .then(setRows)
      .catch(() => { if (!controller.signal.aborted) setError(true) })
      .finally(() => { if (!controller.signal.aborted) setLoading(false) })
    return () => controller.abort()
  }, [bucket, refreshKey])

  const buckets = useMemo(() => toBuckets(rows), [rows])

  return (
    <div className="dash">
      <div className="dash-bar">
        <div><h2>调用与用量趋势</h2><p>按时间汇总，查看不同协议的使用情况</p></div>
        <Segmented value={bucket} onChange={(v) => setBucket(v as typeof bucket)}
          options={[
            { label: '小时', value: 'hour' }, { label: '天', value: 'day' },
            { label: '周', value: 'week' }, { label: '月', value: 'month' },
          ]} />
      </div>
      {loading ? <div className="dash-empty center"><Spin /></div> : error ? <Alert type="warning" showIcon title="统计数据读取失败，请刷新重试。" /> : buckets.length === 0 ? (
        <div className="dash-empty"><Empty description="这个时间粒度下暂无统计记录" /></div>
      ) : (
        <div className="dash-grid">
          <StackedBars
            buckets={buckets}
            title="调用次数"
            valueFmt={(n) => String(Math.round(n))}
            seriesOf={(b) =>
              [...b.byProvider.entries()].map(([p, v]) => ({
                name: providerInfo(p).protocol, value: v.calls, color: providerColor(p),
              }))
            }
          />
          <StackedBars
            buckets={buckets}
            title="Tokens（输入 / 输出）"
            valueFmt={fmtTok}
            seriesOf={(b) => [
              { name: '输入', value: b.inTok, color: '#1d45a8' },
              { name: '输出', value: b.outTok, color: '#0398d5' },
            ]}
          />
        </div>
      )}
    </div>
  )
}
