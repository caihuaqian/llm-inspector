import { useEffect, useRef, useState } from 'react'
import { Alert, Table, Tag } from 'antd'
import type { ColumnsType } from 'antd/es/table'
import { useTranslation } from 'react-i18next'
import { fetchFlowStatus } from './api'
import type { FlowBrief } from './api'
import { processLabel } from './display'

/**
 * 71 号：流观测页——Capture/未Capture 实况 + 已接管流清单。
 * 活流来自扩展 2s 快照；**已结束的流不持久化**（用户裁定）：前端内存
 * 里保留并标「已结束」，刷新页面即清空。两次轮询之间开关完毕的流
 * 不可见（粒度所限，可接受）。
 */

interface Row extends FlowBrief {
  state: 'request' | 'response' | 'closed'
  closedAt?: number
}

function fmtBytes(n: number): string {
  if (n >= 1_048_576) return (n / 1_048_576).toFixed(1) + 'MB'
  if (n >= 1024) return (n / 1024).toFixed(1) + 'KB'
  return `${n}B`
}

function fmtAge(ms: number): { text: string; warn: boolean } {
  const s = ms / 1000
  if (s >= 60) return { text: `${Math.floor(s / 60)}m${Math.floor(s % 60)}s`, warn: true }
  if (s >= 10) return { text: `${s.toFixed(0)}s`, warn: s >= 30 }
  return { text: `${s.toFixed(1)}s`, warn: false }
}

const CLOSED_KEEP = 100 // 已结束保留条数（防长时间监控无限增长）

export function FlowsView() {
  const { t } = useTranslation()
  const [rows, setRows] = useState<Row[]>([])
  const [status, setStatus] = useState<Awaited<ReturnType<typeof fetchFlowStatus>> | null>(null)
  const [error, setError] = useState(false)
  const [now, setNow] = useState(Date.now())
  const seen = useRef(new Map<string, Row>())

  useEffect(() => {
    let alive = true
    const tick = async () => {
      try {
        const d = await fetchFlowStatus()
        if (!alive) return
        setError(false); setStatus(d); setNow(Date.now())
        const map = seen.current
        const liveKeys = new Set(d.open_flows.map(f => `${f.flow}-${f.req}`))
        for (const f of d.open_flows) {
          map.set(`${f.flow}-${f.req}`, { ...f, state: f.phase })
        }
        for (const [k, r] of map) {
          if (!liveKeys.has(k) && r.state !== 'closed') {
            map.set(k, { ...r, state: 'closed', closedAt: Date.now() })
          }
        }
        // 已结束的只留最近 CLOSED_KEEP 条
        const closed = [...map.values()].filter(r => r.state === 'closed')
        if (closed.length > CLOSED_KEEP) {
          closed.sort((a, b) => (b.closedAt ?? 0) - (a.closedAt ?? 0))
          for (const r of closed.slice(CLOSED_KEEP)) map.delete(`${r.flow}-${r.req}`)
        }
        const list = [...map.values()]
        list.sort((a, b) => (a.state === 'closed' ? 1 : 0) - (b.state === 'closed' ? 1 : 0)
          || a.start_ms - b.start_ms)
        setRows(list)
      } catch {
        if (alive) setError(true)
      }
    }
    void tick()
    const t = setInterval(() => void tick(), 2000)
    return () => { alive = false; clearInterval(t) }
  }, [])

  const v = status?.verdict
  const openCount = rows.filter(r => r.state !== 'closed').length
  const closedCount = rows.length - openCount
  const stale = status && status.ts_ms > 0 && now - status.ts_ms > 10_000
  const procCount = rows.reduce((acc, f) => {
    const name = processLabel(f.process)
    acc[name] = (acc[name] ?? 0) + 1
    return acc
  }, {} as Record<string, number>)

  const columns: ColumnsType<Row> = [
    {
      title: t('flows.colAge'), dataIndex: 'start_ms', width: 90,
      render: (_, f) => {
        const end = f.state === 'closed' ? (f.closedAt ?? now) : now
        const a = fmtAge(Math.max(0, end - f.start_ms))
        return <span className="mono" style={{ color: a.warn && f.state !== 'closed' ? '#cf1322' : undefined, fontWeight: a.warn && f.state !== 'closed' ? 600 : 400 }}>{a.text}</span>
      },
      sorter: (a, b) => a.start_ms - b.start_ms, defaultSortOrder: 'ascend',
    },
    { title: t('flows.colFlow'), key: 'flow', width: 90, render: (_, f) => <span className="mono">#{f.flow}·{f.req}</span> },
    { title: t('flows.colProcess'), dataIndex: 'process', width: 170, ellipsis: true, render: processLabel },
    { title: t('flows.colDest'), dataIndex: 'dest', width: 190, ellipsis: true, render: (d: string) => <span className="mono">{d}</span> },
    {
      title: t('flows.colStatus'), dataIndex: 'state', width: 90,
      render: (s: Row['state']) => s === 'response'
        ? <Tag color="processing">{t('flows.stateResponse')}</Tag>
        : s === 'request'
          ? <Tag>{t('flows.stateRequest')}</Tag>
          : <Tag color="default">{t('flows.stateClosed')}</Tag>,
    },
    { title: '↑', dataIndex: 'req_bytes', width: 75, align: 'right', render: fmtBytes },
    { title: '↓', dataIndex: 'resp_bytes', width: 75, align: 'right', render: fmtBytes },
    { title: t('flows.colPid'), dataIndex: 'pid', width: 75, render: (p: number | null) => <span className="mono">{p ?? '—'}</span> },
  ]

  return (
    <div className="page-stack" aria-label={t('flows.ariaLabel')}>
      <section className="dash-cards flows-cards">
        {[
          [t('flows.cardSeen'), v?.seen ?? '—', t('flows.cardSeenNote')],
          [t('flows.cardClaimed'), v?.claimed ?? '—', t('flows.cardClaimedNote')],
          [t('flows.cardPassed'), v?.passed ?? '—', t('flows.cardPassedNote')],
          [t('flows.cardOpen'), openCount, t('flows.cardOpenNote', { count: status?.open_total ?? openCount })],
          [t('flows.cardClosed'), closedCount, t('flows.cardClosedNote')],
        ].map(([label, value, note]) => (
          <div key={String(label)} className="dash-card">
            <span>{label}</span>
            <strong className="mono">{String(value)}</strong>
            <em className="dash-card-note">{note}</em>
          </div>
        ))}
      </section>
      {stale && <Alert type="warning" showIcon
        title={t('flows.staleAlert', { sec: Math.round((now - (status?.ts_ms ?? 0)) / 1000) })} />}
      {error && <Alert type="error" showIcon title={t('flows.readError')} />}
      <section className="calls-panel flows-panel">
        {Object.keys(procCount).length > 0 && (
          <p className="flows-note">
            {t('flows.procDist', { list: Object.entries(procCount).sort((a, b) => b[1] - a[1]).map(([p, c]) => `${p}×${c}`).join(' · ') })}
          </p>
        )}
        <Table<Row> rowKey={f => `${f.flow}-${f.req}`} size="small" columns={columns}
          dataSource={rows} pagination={{ pageSize: 50, hideOnSinglePage: true }}
          locale={{ emptyText: t('flows.empty') }} />
      </section>
    </div>
  )
}
