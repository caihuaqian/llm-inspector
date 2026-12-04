import { useEffect, useMemo, useState } from 'react'
import { Segmented, Empty } from 'antd'

/**
 * 统计 dashboard：时间桶 × provider 聚合（/api/stats）。
 * 视觉规范按 dataviz 技能：薄柱 + 4px 顶端圆角 + 2px 段间隙、
 * 5 色 categorical（已过 validate_palette 六检，dark surface #0d1117）、
 * 悬浮 tooltip、单轴、≥2 系列有图例。无图表库——手写 SVG。
 */

export interface StatsRow {
  bucket: string
  provider: string
  calls: number
  input_tokens: number
  output_tokens: number
}

/** 颜色跟随实体（固定槽位，多出的折进 Other） */
const SLOT = ['#3987e5', '#d95926', '#199e70', '#c98500', '#9085e9']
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
  const W = 640, H = 190, PAD_L = 44, PAD_B = 22, PAD_T = 12
  const plotW = W - PAD_L - 8, plotH = H - PAD_T - PAD_B
  const max = Math.max(1, ...buckets.map((b) => seriesOf(b).reduce((a, s) => a + s.value, 0)))
  const bw = Math.min(26, (plotW / Math.max(1, buckets.length)) - 4)
  const ticks = [0, max / 2, max]

  const legend = useMemo(() => {
    const names = new Map<string, string>()
    for (const b of buckets) for (const s of seriesOf(b)) if (s.value > 0) names.set(s.name, s.color)
    return [...names.entries()]
  }, [buckets])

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
      <svg width={W} height={H} style={{ maxWidth: '100%' }}>
        {ticks.map((t, i) => {
          const y = PAD_T + plotH - (t / max) * plotH
          return (
            <g key={i}>
              <line x1={PAD_L} x2={W - 8} y1={y} y2={y} stroke="#21262d" strokeWidth={1} />
              <text x={PAD_L - 6} y={y + 3} textAnchor="end" fontSize={10} fill="#8b949e" fontFamily="SF Mono, Menlo, monospace">
                {valueFmt(t)}
              </text>
            </g>
          )
        })}
        {buckets.map((b, i) => {
          const x = PAD_L + (i + 0.5) * (plotW / Math.max(1, buckets.length)) - bw / 2
          let y = PAD_T + plotH
          const segs = seriesOf(b).filter((s) => s.value > 0)
          return (
            <g key={b.key} onMouseEnter={() => setHover(i)} onMouseLeave={() => setHover(null)}>
              <rect x={x - 4} y={PAD_T} width={bw + 8} height={plotH} fill={hover === i ? 'rgba(88,166,255,0.05)' : 'transparent'} />
              {segs.map((s, j) => {
                const h = (s.value / max) * plotH
                y -= h
                const gap = j < segs.length - 1 ? 2 : 0 // 段间 2px 表面间隙
                const r = j === segs.length - 1 ? 4 : 0 // 顶端 4px 圆角（数据端）
                return (
                  <rect key={s.name} x={x} y={y + (j > 0 ? gap : 0)} width={bw}
                    height={Math.max(1, h - (j > 0 ? gap : 0))} fill={s.color}
                    rx={r} ry={r} />
                )
              })}
              {buckets.length <= 16 && (
                <text x={x + bw / 2} y={H - 8} textAnchor="middle" fontSize={9} fill="#8b949e">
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

export function Dashboard() {
  const [bucket, setBucket] = useState<'hour' | 'day' | 'week' | 'month'>('hour')
  const [rows, setRows] = useState<StatsRow[]>([])

  useEffect(() => {
    fetch(`http://127.0.0.1:8642/api/stats?bucket=${bucket}`).then((r) => r.json()).then(setRows).catch(() => {})
  }, [bucket])

  const buckets = useMemo(() => toBuckets(rows), [rows])

  return (
    <div className="dash">
      <div className="dash-bar">
        <Segmented value={bucket} onChange={(v) => setBucket(v as typeof bucket)}
          options={[
            { label: '小时', value: 'hour' }, { label: '天', value: 'day' },
            { label: '周', value: 'week' }, { label: '月', value: 'month' },
          ]} />
      </div>
      {buckets.length === 0 ? (
        <Empty description="无统计数据" />
      ) : (
        <div className="dash-grid">
          <StackedBars
            buckets={buckets}
            title="调用次数"
            valueFmt={(n) => String(Math.round(n))}
            seriesOf={(b) =>
              [...b.byProvider.entries()].map(([p, v]) => ({
                name: p, value: v.calls, color: providerColor(p),
              }))
            }
          />
          <StackedBars
            buckets={buckets}
            title="Tokens（输入 / 输出）"
            valueFmt={fmtTok}
            seriesOf={(b) => [
              { name: '输入', value: b.inTok, color: '#3987e5' },
              { name: '输出', value: b.outTok, color: '#d95926' },
            ]}
          />
        </div>
      )}
    </div>
  )
}
