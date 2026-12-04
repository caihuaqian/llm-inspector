import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { Table, Tag, Drawer, Statistic, Row, Col, Spin, Empty, Tabs, Checkbox, Segmented } from 'antd'
import type { ColumnsType } from 'antd/es/table'
import {
  fetchCalls, fetchDetail, fetchSummary, fetchBlob, subscribeCalls,
} from './api'
import type { CallRow, CallDetail, ProviderSummary } from './types'
import { JsonView } from './JsonView'
import { Dashboard } from './Dashboard'
import './App.css'

const PROVIDER_COLORS: Record<string, string> = {
  AnthropicMessages: 'orange',
  OpenAiResponses: 'green',
  OpenAiChatCompletions: 'geekblue',
  LlmGeneric: 'blue',
  Gemini: 'cyan',
  Unknown: 'default',
}

function ts(ms: number): string {
  const d = new Date(ms)
  const hh = String(d.getHours()).padStart(2, '0')
  const mm = String(d.getMinutes()).padStart(2, '0')
  const ss = String(d.getSeconds()).padStart(2, '0')
  return `${hh}:${mm}:${ss}`
}

function fmtTokens(n: number): string {
  if (n >= 1_000_000) return (n / 1_000_000).toFixed(1) + 'M'
  if (n >= 1_000) return (n / 1_000).toFixed(1) + 'k'
  return String(n)
}

export default function App() {
  const [calls, setCalls] = useState<CallRow[]>([])
  const [summary, setSummary] = useState<ProviderSummary[]>([])
  const [loading, setLoading] = useState(true)
  const [live, setLive] = useState(false)
  const [detail, setDetail] = useState<CallDetail | null>(null)
  const [reqJson, setReqJson] = useState<string>('')
  const [respJson, setRespJson] = useState<string>('')
  const [detailLoading, setDetailLoading] = useState(false)
  const flashRefs = useRef<Set<number>>(new Set())
  const [onlyLlm, setOnlyLlm] = useState(true)
  const [view, setView] = useState<'calls' | 'dash'>('calls')

  const refresh = useCallback(async () => {
    try {
      const [c, s] = await Promise.all([fetchCalls(80), fetchSummary()])
      setCalls(c); setSummary(s)
    } catch (e) {
      console.error(e)
    } finally {
      setLoading(false)
    }
  }, [])

  useEffect(() => {
    refresh()
    const cleanup = subscribeCalls(
      (c) => {
        flashRefs.current.add(c.id)
        setCalls((prev) => [c, ...prev].slice(0, 200))
        setSummary((prev) => {
          const i = prev.findIndex((p) => p.provider === c.provider)
          if (i === -1) return prev
          const next = [...prev]
          const p = { ...next[i] }
          p.calls++; p.input_tokens += c.input_tokens; p.output_tokens += c.output_tokens
          next[i] = p
          return next
        })
      },
      setLive,
    )
    return cleanup
  }, [refresh])

  const openDetail = useCallback(async (id: number) => {
    setDetailLoading(true); setReqJson(''); setRespJson('')
    try {
      const d = await fetchDetail(id)
      setDetail(d)
      const [rq, rs] = await Promise.all([
        d.request_blob_ref ? fetchBlob(d.request_blob_ref).catch(() => '(blob 获取失败)') : Promise.resolve(''),
        d.response_blob_ref ? fetchBlob(d.response_blob_ref).catch(() => '(blob 获取失败)') : Promise.resolve(''),
      ])
      setReqJson(rq); setRespJson(rs)
    } catch (e) {
      console.error(e)
    } finally {
      setDetailLoading(false)
    }
  }, [])

  const totals = useMemo(() => {
    const known = summary.filter((s) => s.provider !== 'Unknown')
    return {
      calls: known.reduce((a, s) => a + s.calls, 0),
      inTok: known.reduce((a, s) => a + s.input_tokens, 0),
      outTok: known.reduce((a, s) => a + s.output_tokens, 0),
      cache: known.reduce((a, s) => a + s.cache_read, 0),
    }
  }, [summary])

  const columns: ColumnsType<CallRow> = [
    {
      title: '时间', dataIndex: 'ts_ms', width: 78, render: (v) => <span className="mono dim">{ts(v)}</span>,
    },
    {
      title: 'Provider', dataIndex: 'provider', width: 150,
      render: (v) => <Tag color={PROVIDER_COLORS[v] ?? 'purple'}>{v}</Tag>,
    },
    { title: '模型', dataIndex: 'model', width: 150, ellipsis: true, render: (v) => <span className="mono">{v || '—'}</span> },
    {
      title: '进程', dataIndex: 'process_name', width: 120, ellipsis: true,
      render: (v) => { const b = (v ?? '').split('/').pop(); return <span className="dim">{b || '—'}</span> },
    },
    { title: 'In', dataIndex: 'input_tokens', width: 70, align: 'right', render: (v) => <span className="mono">{v ? fmtTokens(v) : '—'}</span> },
    { title: 'Out', dataIndex: 'output_tokens', width: 70, align: 'right', render: (v) => <span className="mono">{v ? fmtTokens(v) : '—'}</span> },
    { title: 'Cache', dataIndex: 'cache_read', width: 70, align: 'right', render: (v) => <span className="mono dim">{v ? fmtTokens(v) : '—'}</span> },
    { title: '耗时', dataIndex: 'duration_ms', width: 70, align: 'right', render: (v) => <span className="mono dim">{v ? (v / 1000).toFixed(1) + 's' : '—'}</span> },
    {
      title: 'Stop', dataIndex: 'stop_reason', width: 100, ellipsis: true,
      render: (v) => v && v !== 'unknown' ? <span className="dim">{v}</span> : <span className="dim">—</span>,
    },
  ]

  return (
    <div className="app">
      <header className="topbar">
        <div className="brand">
          <span className="logo">◆</span> LLM Inspector
        </div>
        <div className="topbar-right">
          <Segmented value={view} onChange={(v) => setView(v as typeof view)}
            options={[{ label: '调用', value: 'calls' }, { label: '统计', value: 'dash' }]} />
          {view === 'calls' && (
            <Checkbox
              checked={onlyLlm}
              onChange={(e) => setOnlyLlm(e.target.checked)}
            >仅 LLM 调用</Checkbox>
          )}
          <div className={'live ' + (live ? 'on' : '')}>
            <span className="dot" /> {live ? 'LIVE' : 'OFFLINE'}
          </div>
        </div>
      </header>

      <div className="stats">
        <Row gutter={12}>
          <Col span={6}><div className="stat"><Statistic title="LLM 调用" value={totals.calls} /></div></Col>
          <Col span={6}><div className="stat"><Statistic title="输入 tokens" value={fmtTokens(totals.inTok)} /></div></Col>
          <Col span={6}><div className="stat"><Statistic title="输出 tokens" value={fmtTokens(totals.outTok)} /></div></Col>
          <Col span={6}><div className="stat"><Statistic title="缓存命中" value={fmtTokens(totals.cache)} /></div></Col>
        </Row>
      </div>

      <main className="list">
        {view === 'dash' ? <Dashboard /> : loading ? (
          <div className="center"><Spin /></div>
        ) : calls.length === 0 ? (
          <Empty description="暂无记录——启动 capture 后发起一次 LLM 调用" />
        ) : (
          <Table
            size="small"
            rowKey="id"
            dataSource={onlyLlm ? calls.filter((c) => c.provider !== 'Unknown') : calls}
            columns={columns}
            pagination={{ pageSize: 20, showSizeChanger: false, simple: true }}
            onRow={(r) => ({ onClick: () => openDetail(r.id), style: { cursor: 'pointer' } })}
            rowClassName={(r) => (flashRefs.current.has(r.id) ? 'row-flash' : '')}
          />
        )}
      </main>

      <Drawer
        title={detail ? `#${detail.id} · ${detail.model || detail.provider}` : '调用详情'}
        width="min(720px, 90vw)"
        open={!!detail || detailLoading}
        onClose={() => setDetail(null)}
      >
        {detailLoading || !detail ? <div className="center"><Spin /></div> : (
          <>
            <div className="detail-meta">
              <Tag color={PROVIDER_COLORS[detail.provider] ?? 'purple'}>{detail.provider}</Tag>
              {detail.destination && <span className="mono dim">{detail.destination}</span>}
              <span className="dim">pid {detail.pid ?? '—'}</span>
              <span className="dim">{ts(detail.ts_ms)}</span>
              <span className="dim">{(detail.duration_ms / 1000).toFixed(1)}s</span>
            </div>
            <Row gutter={12} className="detail-stats">
              <Col span={6}><Statistic title="In" value={fmtTokens(detail.input_tokens)} /></Col>
              <Col span={6}><Statistic title="Out" value={fmtTokens(detail.output_tokens)} /></Col>
              <Col span={6}><Statistic title="Cache 读" value={fmtTokens(detail.cache_read)} /></Col>
              <Col span={6}><Statistic title="Cache 写" value={fmtTokens(detail.cache_write)} /></Col>
            </Row>
            {detail.content_preview && (
              <div className="preview">
                <div className="preview-label">内容预览</div>
                <div className="preview-text">{detail.content_preview}</div>
              </div>
            )}
            <Tabs
              items={[
                {
                  key: 'req', label: `Request${reqJson ? ` (${fmtTokens(reqJson.length)}B)` : ''}`,
                  children: reqJson ? <JsonView text={reqJson} name="Request" /> : <Empty description="无请求体" image={Empty.PRESENTED_IMAGE_SIMPLE} />,
                },
                {
                  key: 'resp', label: 'Response',
                  children: respJson ? <JsonView text={respJson} name="Response" /> : <Empty description="无响应体" image={Empty.PRESENTED_IMAGE_SIMPLE} />,
                },
              ]}
            />
          </>
        )}
      </Drawer>
    </div>
  )
}
